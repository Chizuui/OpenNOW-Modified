package com.opencloudgaming.opennow

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class AppearanceCustomizationTest {
    @Test fun lockedStylesFallBackAndNoAdsDistributionKeepsTheSavedStyle() {
        val state = OpenNowUiState(adPolicy = null)
        val basic = firstInstallSettings(false)
        assertEquals(InterfaceStyle.Default, basic.interfaceStyle)
        for (style in InterfaceStyle.entries) {
            val saved = basic.withInterfaceStyle(style)
            assertEquals(InterfaceStyle.Default, saved.forAppearanceAccess(false).interfaceStyle)
            assertEquals(style, saved.forAppearanceAccess(state.canCustomizeAppearance).interfaceStyle)
            assertEquals(basic, saved.withAppearanceFrom(basic))
            assertEquals(saved, basic.withAppearanceFrom(saved))
        }
    }

    @Test
    fun lockedAppearanceKeepsSavedColoursAndBackgroundDuringOtherEdits() {
        val saved = AppSettings(
            uiAccent = UiAccent.Violet,
            dynamicColor = true,
            nerdCatalogBackground = true,
            ambientBackgroundEnabled = false,
            catalogBackgroundPreset = CatalogBackgroundPreset.Original,
            nerdCatalogBackgroundUri = "content://images/saved",
            navigationRailBackgroundOpacity = 0.4f,
        )
        val next = AppSettings(showCardTitles = true)

        assertEquals(saved.copy(showCardTitles = true), next.withAppearanceFrom(saved))
    }

    @Test
    fun appearanceIsAvailableWithoutUnlockInNoAdsDistribution() {
        assertFalse(ADS_ENABLED)
        assertTrue(OpenNowUiState().canCustomizeAppearance)
        assertTrue(OpenNowUiState(appearanceCustomizationUnlocked = true).canCustomizeAppearance)
        assertTrue(OpenNowUiState(androidTvProfile = true).canCustomizeAppearance)
    }
}
