# NVST transport recovery

These changes follow the static macOS/Windows parity audit at dev `7ce3cd54`.
Evidence references name functions in the research reports, not live captures.
No official client was run and no NVIDIA/GFN connection was made.

## Recovery policy

Pending reference-picture invalidation ranges retry every 100 ms, measured from
the later of queueing the range and successful local control admission. Sender
frame-number gaps start invalidation directly, as packet-level loss already did.
The first loss fixes the episode's 250 ms IDR-backstop deadline; extending the
range and retrying it do not move that deadline. An assembled recovery frame
discards pending invalidations. IDR requests have their own 100 ms retry timer.

RFI remains available for every typed-frame episode. A late response is not proof
that the server lacks RFI support. No unsupported-episode threshold is introduced:
the audit verifies repeated pending requests, not a threshold that permanently
disables the feature. The 250 ms backstop and unconditional RefPic-I clearing are
retained OpenNOW policies, not claims of full GFN policy parity.

The audit's TR15/TR16/TR18 cite **D** macOS `0xf4960`, `0xf3c80` and Windows
`0x18071e160`, `0x180721240`, `0x180721fd0`, `0x180722720`. The collector retry
constants at macOS `0xd6ae88` and Windows `0x1812f1d18` are 100.0 ms.

## Packet recovery and liveness

NACK tracking is bounded to 2048 individual packet indices. Overlapping requests
do not reset an existing packet's original deadline, attempt count, or retry
timer. Resolving holes removes entries rather than splitting range-owned state.
Overflow requests IDR and preserves already tracked losses. Each report still
contains at most 64 contiguous missing packets. The encoder already places
`stream_index` in byte 1 of the v2 payload; no wire-format change is needed.
Receive diagnostics expose pending-packet count and tracker overflow count.

TR09/TR10/TR11 cite **D** macOS `0x256310`, `0x25eae0`, `0x25eb30`, `0xf6d730`
and Windows `0x18047ec60`, `0x1806c9120`; Windows startup logs establish 2048
pending requests, a 52 ms wait, three attempts, and 4 ms extra retry backoff.

Both plain reorder and FEC queues are polled from the socket loops. A gap that
already has a 52 ms deadline expires without requiring another packet, allowing
buffered successors to proceed through the existing discontinuity/RFI path.
TR13 cites **D** macOS timed source-queue operations and **L** Windows
`NACK waiting queue limit time: 52 ms`.

That wait applies only when the seat retransmits. The alliance seat YES offers
`video[0].enableRtpNack:0`, and in five sessions on 1 January 2027 about 1% of the
requested packets arrived in time (28 of 7357 in the last). Waiting there only
delayed the request for a recovery frame. When the offer is 0, a gap now waits
16 ms and no NACK is sent; a missing or 1 offer keeps the 52 ms. In the official
Windows client (static analysis) the plain queue without NACK uses
`general.rtpQueueMaxDurationMs`, 8 ms by default and set to 8 or 16 ms by
connection type (`0x1802d9a7e`, `0x180222ec2`, `0x180222eef`); 52 ms is swapped in
only while NACK is active (`0x1803a7880`).

FEC blocks wait for retransmission side by side. A block's 52 ms wait starts
when a packet from a later block arrives, and a hole's when the block behind it
arrives, not when the gap reaches the head of the queue; before this, a loss
that damaged N blocks held the queue for N × 52 ms. Each gap is queued for a NACK
as soon as it is evident, and up to eight reports leave per 4 ms tick, first
requests ahead of retries. A stalled block asks for every missing data run it
needs to reconstruct. Giving up on one gap forgets only that gap's requests, and
a complete frame between two abandoned gaps is still delivered. The plain
reorder queue, used only when a stream carries no FEC layout, still waits per
gap in sequence.

Unified-socket Mjolnir calls the same produced-frame watchdog and publishes the
same typed stall and recovery events as the dedicated receiver. Authenticated
partial video can no longer keep that route frozen indefinitely while resetting
packet liveness. TR28 is verified by reading both OpenNOW receive loops; the
existing watchdog deadlines are unchanged.

Prepared-session video startup waits for the existing PLAY-completion signal.
The bundle records that signal in the feedback state shared with dedicated
Mjolnir, so the first-video budget begins at PLAY rather than worker creation.
Early authenticated partial video does not start a frame-progress deadline before
PLAY or consume the first-video allowance. Only the first authenticated video
packet after PLAY starts the idle and frame-progress budgets. Sessions without
the PLAY gate retain their immediate startup deadline.
The core's bounded PLAY gate still owns failure when PLAY never completes and
stops both workers on startup failure.

## Input under loss

Keys, buttons, mouse motion and gamepad states share one SCTP association. After
a lost packet SCTP may send only one to four packets per round trip, so input
that arrives faster than that queues up. Until this was changed, up to 64 KiB of
mouse motion and gamepad states queued inside SCTP, where it did not expire and
went out before a waiting key, and a retransmission waited at least one second,
doubling up to a minute. A few lost packets at a high ping delayed every input by
seconds, and an outage of a few seconds ended the session.

The official Windows client (static analysis, defaults that the server may
override) uses Google's dcsctp with a retransmission timeout of 500 ms at first,
300 ms at least and 1000 ms at most. Keys, buttons, wheel and mouse motion share
the ordered reliable control channel; gamepad states use an unordered channel
with a lifetime. It collects mouse motion for up to 4 ms, sends it at once when a
key or button follows, and adds up a group of more than 20 relative moves.

OpenNOW now does the following:

- It uses the same three timeout values, set in `vendor/str0m`. It does not use
  the official 220 ms minimum for the round-trip variance, which gave no clear gain.
- Motion, meaning relative and absolute mouse moves and plain gamepad states, is
  handed to SCTP only while at most 4096 bytes are buffered there
  (`MOTION_BUDGET`). Everything else keeps the 64 KiB budget.
- Motion that has to wait stays in `NvstInputDelivery` and merges there. Relative
  moves add up; a newer absolute position or gamepad state replaces the older one.
  Nothing merges past a key or button, and gamepad states with different buttons
  are never merged, so no press is lost.
- A key or button takes the motion captured before it along without the
  4096-byte limit, so a click lands where the player aimed.
- When 256 messages wait, further motion is dropped and counted. It no longer
  ends the session.

Mouse motion stays off the reliable channel. There, one lost move would hold back
every later move and key until it is resent. On its own unordered channel with a
300 ms lifetime a lost packet delays only itself.

The limit has a cost. A window of 4096 bytes per round trip is less than a
1000 Hz mouse and a gamepad produce above roughly 70 ms, so on a clean link at
90 to 250 ms moves are merged and arrive later than without the limit, mostly by
less than 30 ms and at most by 50 ms in the simulation. 8 KiB avoids this up to
120 ms, but keys then wait several times longer after a loss.

OpenNOW does not copy the official 4 ms collection of mouse motion. In the simulation it
cut the packets to a third, but it delayed motion on good links and did not clearly help on
bad ones. Each mouse count waited this many milliseconds beyond the one-way delay (median /
95th percentile):

| Link | Sent at once | Collected for 4 ms |
|---|---|---|
| 10 to 60 ms, clean | 0 / 0 | 1 / 3 |
| 90 ms, clean | 0 / 8 | 1 / 3 |
| 120 ms, clean | 2 / 43 | 2 / 21 |
| 40 ms, 1% loss | 3 / 5 | 4 / 7 |
| 40 ms, 3% loss | 4 / 44 | 4 / 27 |
| 60 ms, 3% loss | 4 / 68 | 5 / 71 |
| 120 ms, 2% loss | 6 / 136 | 5 / 113 |
| 40 ms, 8% loss | 4 / 137 | 5 / 189 |

`nvst_input_latency_tests.rs` runs the real encoder, queue and SCTP stack over a
simulated link with a virtual clock and holds these limits.

## Header parsing and deferred layouts

The canonical header parser requires signature bytes `0x47 0x53` and decodes
frame type from the low nibble of byte 3. Nonzero priority cannot hide a recovery
frame. TR06 cites **D** macOS `GsFrameHeader` serialization at `0x23c500` and
`0x23c540`. Short `0x01` and cloud `0x81` headers retain their existing byte-3
interpretation because the audit does not verify the canonical conversion for
those representations.

The following remain deferred:

- Sender capture time: the reports establish a u32 field but do not provide its
  canonical offset/endianness. The compact Mjolnir representation is different.
  No offset, unit, or local replacement timestamp is invented.
- Recovery-mode `0x312`: TR17 establishes a 16-byte payload and enter/reset
  branches, but the mounted reports do not give the complete field layout.
- RefPic-I configuration-dependent clearing and recovery-mode trigger thresholds
  require the negotiation owner's typed policy; this transport-only change does
  not add DESCRIBE or ANNOUNCE fields.
- NACK feasibility toggles and the initial 1 ms send delay are unchanged. The
  shipped change fixes tracking lifetime, capacity, overflow, and timer drain,
  rather than changing the rest of the feedback policy.

Focused tests cover prioritized canonical recovery frames, sender-only gaps,
RFI retransmission/deadline preservation, later RFI episodes, per-packet NACK
aging/attempt limits/overflow, idle reorder/FEC expiry, unified-loop watchdog
events, and delayed-PLAY startup budgets using only local authenticated packet
fixtures. The PLAY-clock change follows the existing OpenNOW coordinator's
ownership contract; it is not a new GFN timeout value.
