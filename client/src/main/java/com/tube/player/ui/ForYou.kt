package com.tube.player.ui

import android.content.Context
import com.tube.player.youtube.FeedItem
import com.tube.player.youtube.VideoItem
import kotlin.random.Random

/**
 * «Для вас» без аккаунта (или когда YouTube не дал рекомендаций — например, у аккаунта выключена история).
 *
 * Раньше лента = похожие на 3 последних просмотренных, всегда в одном порядке: пока не посмотришь новое,
 * неделями одни и те же видео, и «потянуть вниз» ничего не меняло. Теперь каждое обновление:
 * - берёт другие «зёрна» — самое свежее просмотренное и случайные из последних [HISTORY_WINDOW] (свежие вероятнее);
 * - добавляет свежие видео подписок;
 * - перемешивает внутри небольших блоков (самое похожее остаётся наверху, но порядок другой);
 * - уводит в конец то, что уже показывали в начале ленты последние дни ([ShownStore]);
 * - подгружается дальше по прокрутке — следующими зёрнами.
 */
object ForYouMix {
    const val HISTORY_WINDOW = 40
    const val SEEDS_PER_PAGE = 3
    const val MAX_PAGES = 6

    /**
     * Зёрна для страницы: на первой — всегда самое свежее просмотренное (лента отзывается на просмотр сразу),
     * остальные — случайно с весом 1/(место+2) из последних [HISTORY_WINDOW], без уже использованных.
     */
    fun seeds(history: List<String>, used: Set<String>, count: Int, random: Random): List<String> {
        val pool = history.distinct().take(HISTORY_WINDOW).filter { it !in used }.toMutableList()
        if (pool.isEmpty()) return emptyList()
        val out = ArrayList<String>()
        if (used.isEmpty()) out += pool.removeAt(0)
        while (out.size < count && pool.isNotEmpty()) {
            val weights = pool.indices.map { 1.0 / (it + 2) }
            var r = random.nextDouble() * weights.sum()
            var pick = pool.lastIndex
            for (i in pool.indices) {
                r -= weights[i]
                if (r <= 0) { pick = i; break }
            }
            out += pool.removeAt(pick)
        }
        return out
    }

    /**
     * Смешать источники: перемешать каждый внутри блоков по [block], брать по очереди, без просмотренных и повторов;
     * показанные недавно ([shown]) — после остальных, в том же порядке.
     */
    fun mix(
        lists: List<List<FeedItem>>,
        watched: Set<String>,
        shown: Set<String>,
        random: Random,
        block: Int = 4,
    ): List<FeedItem> {
        val shuffled = lists.map { list -> list.chunked(block).flatMap { it.shuffled(random) } }
        val all = MainViewModel.interleave(shuffled).filter { it !is VideoItem || it.id !in watched }
        val (old, fresh) = all.partition { it is VideoItem && it.id in shown }
        return fresh + old
    }

    /** Свежие (до [days] дней) непросмотренные видео подписок — по одному-два от канала, не больше [limit]. */
    fun freshFromSubscriptions(videos: List<VideoItem>, watched: Set<String>, now: Long, random: Random, days: Int = 14, limit: Int = 12): List<VideoItem> {
        val since = now - days * 24 * 3_600_000L
        return videos.asSequence()
            .filter { it.uploadedAt >= since && it.id !in watched && !it.short }
            .groupBy { it.channelUrl ?: it.channel }.values
            .flatMap { it.sortedByDescending { v -> v.uploadedAt }.take(2) }
            .shuffled(random)
            .take(limit)
    }
}

/**
 * Что уже показывали в начале «Для вас» (id → когда). Хранится [TTL_MS], не больше [MAX] записей —
 * чтобы после перезапуска приложения те же карточки не стояли первыми.
 */
class ShownStore(context: Context, private val now: () -> Long = System::currentTimeMillis) {
    private val prefs = context.getSharedPreferences("for_you", Context.MODE_PRIVATE)

    fun recent(): Set<String> = read().keys

    fun remember(ids: List<String>) {
        val map = read().toMutableMap()
        val t = now()
        ids.forEach { map[it] = t }
        val kept = map.entries.sortedByDescending { it.value }.take(MAX)
        prefs.edit().putString(KEY, kept.joinToString(",") { "${it.key}:${it.value}" }).apply()
    }

    private fun read(): Map<String, Long> {
        val cutoff = now() - TTL_MS
        return prefs.getString(KEY, "").orEmpty().split(',').mapNotNull { part ->
            val i = part.lastIndexOf(':')
            if (i <= 0) return@mapNotNull null
            val time = part.substring(i + 1).toLongOrNull() ?: return@mapNotNull null
            if (time < cutoff) null else part.substring(0, i) to time
        }.toMap()
    }

    companion object {
        private const val KEY = "shown"
        const val TTL_MS = 3 * 24 * 3_600_000L
        const val MAX = 300
        /** Сколько первых карточек обновления считаются «показанными». */
        const val TOP = 12
    }
}
