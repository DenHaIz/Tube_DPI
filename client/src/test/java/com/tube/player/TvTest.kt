package com.tube.player

import android.app.Application
import androidx.activity.ComponentActivity
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.compose.ui.ExperimentalComposeUiApi
import androidx.compose.ui.input.InputMode
import androidx.compose.ui.input.key.Key
import androidx.compose.ui.platform.LocalInputModeManager
import androidx.compose.ui.test.ExperimentalTestApi
import androidx.compose.ui.test.hasAnyAncestor
import androidx.compose.ui.test.hasAnyDescendant
import androidx.compose.ui.test.hasText
import androidx.compose.ui.test.hasContentDescription
import androidx.compose.ui.test.hasTestTag
import androidx.compose.ui.test.isFocused
import androidx.compose.ui.test.junit4.createAndroidComposeRule
import androidx.compose.ui.test.onRoot
import androidx.compose.ui.test.performKeyInput
import androidx.compose.ui.test.pressKey
import androidx.test.core.app.ApplicationProvider
import androidx.test.ext.junit.runners.AndroidJUnit4
import com.tube.player.player.PlaybackState
import com.tube.player.ui.HomeSection
import com.tube.player.ui.LocalTv
import com.tube.player.ui.MainViewModel
import com.tube.player.ui.PlayerShell
import com.tube.player.ui.Sheet
import com.tube.player.ui.ShellActions
import com.tube.player.youtube.VideoDetails
import com.tube.player.youtube.VideoItem
import com.tube.ui.theme.TubePalette
import com.tube.ui.theme.TubeTheme
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.annotation.Config
import org.robolectric.annotation.GraphicsMode

/**
 * Телевизор: всё делается пультом. Фокус сам встаёт на экран, стрелки ходят по карточкам, «ОК» открывает видео
 * сразу во весь экран; там «ОК»/стрелки управляют плеером; лист настроек не выпускает фокус к экрану под ним.
 */
@OptIn(ExperimentalTestApi::class, ExperimentalComposeUiApi::class)
@RunWith(AndroidJUnit4::class)
@GraphicsMode(GraphicsMode.Mode.NATIVE)
@Config(sdk = [35], qualifiers = "w960dp-h540dp-land-television-xhdpi")
class TvTest {

    @get:Rule
    val compose = createAndroidComposeRule<ComponentActivity>()

    private val app get() = ApplicationProvider.getApplicationContext<PlayerApp>()

    private fun videos(n: Int = 9) = (0 until n).map { i ->
        VideoItem(
            url = "https://www.youtube.com/watch?v=video${i}xxxxx".take(43),
            title = "Видео $i",
            channel = "Канал $i",
            channelUrl = "https://www.youtube.com/channel/UC$i",
            duration = 600L + i,
            views = 1000L * (i + 1),
        )
    }

    private var fullscreen by mutableStateOf(false)

    private fun render(sheet: Sheet = Sheet.None): MainViewModel {
        val vm = MainViewModel(app as Application)
        vm.preloadHome(HomeSection.ForYou, videos())
        val actions = ShellActions(enterPip = {}, setFullscreen = { fullscreen = it }, share = {}, popup = {}, background = {})
        compose.setContent {
            // Как на телевизоре: ввод с пульта (не касания) — кнопки и карточки могут брать фокус.
            val input = LocalInputModeManager.current
            LaunchedEffect(Unit) { input.requestInputMode(InputMode.Keyboard) }
            CompositionLocalProvider(LocalTv provides true) {
                TubeTheme(darkTheme = true, palette = TubePalette.Violet) {
                    PlayerShell(vm, actions, pip = false, fullscreen = fullscreen, initialSheet = sheet)
                }
            }
        }
        settle()
        return vm
    }

    private fun settle() {
        compose.mainClock.advanceTimeBy(1_000)
        compose.waitForIdle()
    }

    private fun press(key: Key, times: Int = 1) {
        repeat(times) {
            compose.onRoot().performKeyInput { pressKey(key) }
            compose.mainClock.advanceTimeBy(200)
            compose.waitForIdle()
        }
    }

    private fun focusedCount(matcher: androidx.compose.ui.test.SemanticsMatcher = isFocused()) =
        compose.onAllNodes(matcher, useUnmergedTree = true).fetchSemanticsNodes().size

    @Test
    fun focusStartsOnScreenAndWalksCards() {
        val vm = render()
        // Фокус встал сам — без касаний.
        assertTrue("nothing focused", focusedCount() == 1)
        // Вниз — с чипов разделов на первую карточку, вправо — на вторую (сетка в три колонки).
        press(Key.DirectionDown)
        assertTrue("first card not focused", focusedCount(isFocused() and hasAnyDescendant(hasText("Видео 0"))) == 1)
        press(Key.DirectionRight)
        assertTrue("second card not focused", focusedCount(isFocused() and hasAnyDescendant(hasText("Видео 1"))) == 1)
        // Дальше вправо — боковая панель; «ОК» по «Подписки» переключает вкладку.
        press(Key.DirectionRight, 2)
        press(Key.DirectionDown, 2)
        press(Key.DirectionCenter)
        settle()
        assertTrue("tab not switched from the rail", vm.tab != com.tube.player.ui.Tab.Home)
        // Фокус — снова на экране (новая вкладка), а не потерян.
        settle()
        assertTrue("focus lost after tab switch", focusedCount() == 1)
    }

    @Test
    fun remoteControlsPlayer() {
        val vm = render()
        val v = videos().first()
        compose.runOnUiThread {
            app.container.playback.preview(PlaybackState(item = v, details = VideoDetails(item = v, description = "", descriptionHtml = false, likes = 10, subscribers = 100, related = videos().drop(1), chapters = emptyList())))
        }
        vm.playerExpanded = true
        settle()
        settle()
        assertTrue(fullscreen)
        assertTrue("player not focused", focusedCount(isFocused() and hasTestTag("player")) == 1)
        // Кнопка «пауза/играть» пульта работает, пока фокус у видео.
        val player = app.container.playback.player
        compose.runOnUiThread { player.pause() }
        press(Key.MediaPlayPause)
        assertTrue("media key ignored", player.playWhenReady)
        compose.runOnUiThread { player.pause() }
        // ↓ — контролы с фокусом на «пауза/играть»; сверху — название видео, кнопки выхода из полного экрана нет («назад»).
        press(Key.DirectionDown)
        settle()
        assertTrue("play button not focused", focusedCount(isFocused() and (hasContentDescription("Играть") or hasContentDescription("Пауза"))) == 1)
        assertTrue("no title in controls", compose.onAllNodes(hasText(v.title)).fetchSemanticsNodes().isNotEmpty())
        assertTrue("fullscreen-exit button on TV", compose.onAllNodes(hasContentDescription("Во весь экран")).fetchSemanticsNodes().isEmpty())
        // ↓ — полоса прокрутки, ↑ — обратно на «пауза/играть» (без лишних остановок).
        press(Key.DirectionDown)
        press(Key.DirectionUp)
        assertTrue("up from seek bar misses play", focusedCount(isFocused() and (hasContentDescription("Играть") or hasContentDescription("Пауза"))) == 1)
        // «Назад» сначала прячет контролы — фокус возвращается к видео, страница не закрывается.
        compose.runOnUiThread { compose.activity.onBackPressedDispatcher.onBackPressed() }
        settle()
        assertTrue(fullscreen)
        assertTrue("focus not back on player", focusedCount(isFocused() and hasTestTag("player")) == 1)
        // Следующий «назад» — к странице видео; там «ОК» по плееру снова во весь экран.
        compose.runOnUiThread { compose.activity.onBackPressedDispatcher.onBackPressed() }
        settle()
        assertFalse(fullscreen)
        assertTrue(vm.playerExpanded)
        settle()
        assertTrue("page player not focused", focusedCount(isFocused() and hasTestTag("player")) == 1)
        // Вправо — к похожим; фокус не уходит на экран под страницей видео.
        press(Key.DirectionRight, 3)
        assertTrue("focus left the video page", focusedCount() == 1)
        press(Key.DirectionLeft, 6)
        press(Key.DirectionCenter)
        settle()
        assertTrue("fullscreen again", fullscreen)
    }

    @Test
    fun sheetKeepsFocus() {
        render(sheet = Sheet.Settings)
        settle()
        val inSheet = isFocused() and hasAnyAncestor(hasTestTag("sheet"))
        assertTrue("sheet did not take focus", focusedCount(inSheet) == 1)
        press(Key.DirectionLeft, 6)
        press(Key.DirectionUp, 3)
        assertTrue("focus escaped the sheet", focusedCount(inSheet) == 1)
        press(Key.DirectionDown, 8)
        assertTrue("focus escaped the sheet", focusedCount(inSheet) == 1)
    }
}
