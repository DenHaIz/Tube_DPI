package com.tube.player.ui

import androidx.compose.runtime.Stable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import com.tube.player.youtube.FeedItem
import com.tube.player.youtube.Paged
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Job
import kotlinx.coroutines.launch
import org.schabi.newpipe.extractor.Page

/** Список с подгрузкой: первая страница, «ещё» по прокрутке, ошибка с повтором. */
data class FeedState(
    val items: List<FeedItem> = emptyList(),
    val loading: Boolean = true,
    val loadingMore: Boolean = false,
    val error: String? = null,
    val end: Boolean = false,
)

@Stable
class Feed(
    private val scope: CoroutineScope,
    private val first: suspend () -> Paged<FeedItem>,
    private val more: (suspend (Page) -> Paged<FeedItem>)? = null,
) {
    var state by mutableStateOf(FeedState())
        private set
    private var next: Page? = null
    private var job: Job? = null
    private var started = false
    private var startedAt = 0L

    /** Загрузить первую страницу, если ещё не загружали (или загружали раньше, чем [maxAgeMs] назад). */
    fun ensure(maxAgeMs: Long = Long.MAX_VALUE) {
        if (!started || (!state.loading && System.currentTimeMillis() - startedAt > maxAgeMs)) refresh()
    }

    fun refresh() {
        started = true
        startedAt = System.currentTimeMillis()
        job?.cancel()
        state = state.copy(loading = true, loadingMore = false, error = null)
        job = scope.launch {
            try {
                val page = first()
                next = page.next
                state = FeedState(page.items.distinctBy { it.url }, loading = false, end = page.next == null || more == null)
            } catch (e: CancellationException) {
                throw e
            } catch (e: Exception) {
                state = state.copy(loading = false, error = e.message ?: e.javaClass.simpleName)
            }
        }
    }

    fun loadMore() {
        val page = next ?: return
        val loader = more ?: return
        if (state.loading || state.loadingMore || state.end) return
        state = state.copy(loadingMore = true)
        job = scope.launch {
            try {
                var current: Page? = page
                var items = state.items
                var end = false
                // Страница без новых карточек (всё — повторы уже показанных) не должна останавливать ленту:
                // подгрузка по прокрутке ждёт роста списка. Берём следующие, не больше трёх подряд.
                for (attempt in 0 until 3) {
                    val result = loader(current ?: break)
                    current = result.next
                    val merged = (items + result.items).distinctBy { it.url }
                    val added = merged.size > items.size
                    items = merged
                    end = result.next == null || result.items.isEmpty()
                    if (added || end) break
                }
                next = current
                state = state.copy(items = items, loadingMore = false, end = end || current == null)
            } catch (e: CancellationException) {
                throw e
            } catch (e: Exception) {
                // Разовый сбой не обрывает ленту навсегда: следующая прокрутка к концу попробует снова.
                state = state.copy(loadingMore = false)
            }
        }
    }

    companion object {
        /** Готовый список — для превью и скриншотов. */
        fun of(scope: CoroutineScope, items: List<FeedItem>) = Feed(scope, { Paged(items, null) }).apply {
            started = true
            startedAt = Long.MAX_VALUE // готовые данные не устаревают
            state = FeedState(items, loading = false, end = true)
        }
    }
}
