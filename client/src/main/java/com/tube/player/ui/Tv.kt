package com.tube.player.ui

import android.app.UiModeManager
import android.content.Context
import android.content.pm.PackageManager
import android.content.res.Configuration
import androidx.compose.runtime.staticCompositionLocalOf
import androidx.compose.ui.input.key.Key
import androidx.compose.ui.input.key.KeyEvent
import androidx.compose.ui.input.key.key
import androidx.compose.ui.unit.dp

/**
 * Телевизор (Android TV, Google TV): управление пультом — стрелки, «ОК», «Назад», кнопки плеера.
 * Раскладка — планшетная боком (вкладки в боковой панели), видео открывается сразу во весь экран.
 */
val LocalTv = staticCompositionLocalOf { false }

fun Context.isTv(): Boolean {
    val ui = getSystemService(UiModeManager::class.java)
    return ui?.currentModeType == Configuration.UI_MODE_TYPE_TELEVISION ||
        packageManager.hasSystemFeature(PackageManager.FEATURE_LEANBACK)
}

/** Поля от краёв экрана телевизора: часть телевизоров обрезает края картинки (overscan). */
object TvSafe {
    val Horizontal = 32.dp
    val Vertical = 20.dp
}

/** Колонка сетки на телевизоре — уже, чем на планшете: в ряд помещается три-четыре видео, как в YouTube на ТВ. */
val TvGridMinCell = 240.dp

object TvKeys {
    fun isSelect(e: KeyEvent) = e.key == Key.DirectionCenter || e.key == Key.Enter || e.key == Key.NumPadEnter
    fun isDirection(e: KeyEvent) = e.key == Key.DirectionLeft || e.key == Key.DirectionRight || e.key == Key.DirectionUp || e.key == Key.DirectionDown

    /** Шаг перемотки с пульта: нажатие — 10 с; удержание — 30 с, дальше — 1/40 видео (не меньше минуты). */
    fun seekStep(repeat: Int, duration: Long): Long = when {
        repeat > 20 -> maxOf(60_000L, duration / 40)
        repeat > 6 -> 30_000L
        else -> 10_000L
    }

    /** Стрелки и «ОК» на пульте (android.view.KeyEvent) — для возврата фокуса, если он потерялся. */
    fun isNavigation(keyCode: Int) = keyCode in setOf(
        android.view.KeyEvent.KEYCODE_DPAD_UP, android.view.KeyEvent.KEYCODE_DPAD_DOWN,
        android.view.KeyEvent.KEYCODE_DPAD_LEFT, android.view.KeyEvent.KEYCODE_DPAD_RIGHT,
        android.view.KeyEvent.KEYCODE_DPAD_CENTER, android.view.KeyEvent.KEYCODE_ENTER,
    )
}
