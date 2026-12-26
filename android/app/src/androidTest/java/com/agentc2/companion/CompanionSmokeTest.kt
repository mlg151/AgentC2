package com.agentc2.companion

import android.content.Context
import android.content.ContextWrapper
import android.content.SharedPreferences
import androidx.compose.ui.test.*
import androidx.compose.ui.test.junit4.createAndroidComposeRule
import androidx.test.ext.junit.runners.AndroidJUnit4
import org.junit.Assert.*
import org.junit.Rule
import org.junit.Test
import org.junit.runner.RunWith

@RunWith(AndroidJUnit4::class)
class CompanionSmokeTest {
    @get:Rule val compose = createAndroidComposeRule<MainActivity>()

    @Test fun pairingSurvivesRestartAndRejectsCredentialsFromAnotherOrigin() {
        // Keep the real Android Keystore, but isolate the fixture's address book.
        val context = object : ContextWrapper(compose.activity.applicationContext) {
            override fun getSharedPreferences(name: String, mode: Int): SharedPreferences =
                super.getSharedPreferences("pairing-test-$name", mode)
        }
        val origin = "https://fixture.tail.ts.net:443"
        val deployedOrigin = "https://Fixture.Tail.ts.net:443"
        val other = "https://other.tail.ts.net:443"
        val first = Pairings(context)
        first.prefs.edit().clear().commit()
        try {
            assertNull(first.read(origin))
            val storageFailure = object : ContextWrapper(context) {
                override fun getSharedPreferences(name: String, mode: Int): SharedPreferences =
                    object : SharedPreferences by first.prefs {
                        override fun edit(): SharedPreferences.Editor =
                            object : SharedPreferences.Editor by first.prefs.edit() {
                                override fun putString(key: String?, value: String?) = this
                                override fun putStringSet(key: String?, values: Set<String>?) = this
                                override fun commit() = false
                            }
                    }
            }
            assertThrows(IllegalStateException::class.java) { Pairings(storageFailure).save(origin, "unsaved") }
            assertFalse(first.hasCredential(origin))
            first.save(deployedOrigin, "fixture-cookie")
            val restored = Pairings(context)
            assertEquals("fixture-cookie", restored.read(origin))
            assertTrue(restored.hasCredential(origin))
            val stored = requireNotNull(restored.prefs.getString("device.$deployedOrigin", null))
            assertNotEquals("fixture-cookie", stored)
            restored.prefs.edit().putString("device.$other", stored).commit()
            assertNull(restored.read(other))
            restored.save(other, "other-cookie")
            restored.prefs.edit().putString("baseline.$origin", "seen")
                .putString("summary.$origin", "pending").putLong("sync.$origin", 1L).commit()
            restored.save(origin, "replacement-cookie")
            assertFalse(restored.forget(origin, "fixture-cookie"))
            assertEquals("replacement-cookie", first.read(origin))
            assertTrue(restored.prefs.contains("baseline.$origin"))
            assertTrue(restored.forget(origin, "replacement-cookie"))
            assertTrue(first.forget(origin, "replacement-cookie"))
            assertNull(first.read(origin))
            assertFalse(first.prefs.contains("device.$deployedOrigin"))
            assertEquals("other-cookie", first.read(other))
            for (prefix in listOf("baseline", "summary", "sync")) {
                assertFalse(first.prefs.contains("$prefix.$origin"))
            }
        } finally {
            first.prefs.edit().clear().commit()
        }
    }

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
