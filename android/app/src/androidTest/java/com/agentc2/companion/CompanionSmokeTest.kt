package com.agentc2.companion

import androidx.compose.ui.test.*
import androidx.compose.ui.test.junit4.createAndroidComposeRule
import androidx.test.ext.junit.runners.AndroidJUnit4
import org.junit.Rule
import org.junit.Test
import org.junit.runner.RunWith

@RunWith(AndroidJUnit4::class)
class CompanionSmokeTest {
    @get:Rule val compose = createAndroidComposeRule<MainActivity>()

    @Test fun nativePairingRejectsPublicOriginsAndKeepsEditsAcrossRecreation() {
        val field = compose.onNode(hasSetTextAction())
        field.performTextReplacement("https://untrusted.example")
        compose.onNodeWithText("Connect").performScrollTo().performClick()
        compose.onNodeWithText("Use a private Tailscale address or pairing link.").assertExists()
        field.performTextReplacement("https://desktop.example.ts.net")
        compose.activityRule.scenario.recreate()
        compose.onNode(hasSetTextAction()).assertTextContains("https://desktop.example.ts.net")
    }
}
