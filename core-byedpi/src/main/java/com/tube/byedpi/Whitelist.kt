package com.tube.byedpi

import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.async
import kotlinx.coroutines.awaitAll
import kotlinx.coroutines.coroutineScope
import kotlinx.coroutines.withContext
import java.net.InetAddress
import java.net.InetSocketAddress
import java.net.Socket

/**
 * Режим «белого списка» (мобильный интернет в РФ с 2025 г.): пропускаются только адреса и имена из списка Минцифры,
 * всё остальное отбрасывается ещё до TLS — соединение с зарубежным адресом даже не устанавливается. Обход DPI тут
 * бессилен (до YouTube не доходит ни один пакет), без внешнего сервера ничего не сделать — перебирать стратегии
 * бессмысленно, а записывать их «сломанными» вредно: после снятия ограничений они снова нужны.
 *
 * Признак: российские сайты из списка открывают TCP-соединение, а ни один из крупных зарубежных адресов
 * (публичные DNS Google, Cloudflare, Quad9, CDN Fastly, GitHub) — нет. Обычная блокировка YouTube режет по имени
 * сайта в TLS и TCP-соединения к этим адресам не трогает. Нет связи совсем — это не белый список.
 */
object Whitelist {

    data class Check(val domesticOk: Boolean, val foreignOk: Boolean) {
        val whitelisted: Boolean get() = domesticOk && !foreignOk
    }

    /** Сайты из белого списка (по системному DNS — он в этом режиме их отдаёт). */
    val Domestic = listOf("ya.ru", "vk.com", "gosuslugi.ru", "sberbank.ru")

    /** Зарубежные адреса, которые обычная блокировка не трогает на уровне TCP. */
    val Foreign = listOf("8.8.8.8", "1.1.1.1", "9.9.9.9", "151.101.1.69", "140.82.112.3")

    private const val PORT = 443
    private const val TIMEOUT_MS = 3000

    /**
     * Проверка, ~3 с в худшем случае (всё параллельно). [connect] и [resolve] подменяются в тестах.
     */
    suspend fun check(
        connect: (InetAddress, Int) -> Boolean = ::tcp,
        resolve: (String) -> List<InetAddress> = { host -> InetAddress.getAllByName(host).filter { !it.isLoopbackAddress && !it.isAnyLocalAddress } },
    ): Check = withContext(Dispatchers.IO) {
        coroutineScope {
            val foreign = Foreign.map { ip -> async { runCatching { connect(InetAddress.getByName(ip), TIMEOUT_MS) }.getOrDefault(false) } }
            val domestic = Domestic.map { host ->
                async { runCatching { resolve(host).take(2).any { connect(it, TIMEOUT_MS) } }.getOrDefault(false) }
            }
            Check(domesticOk = domestic.awaitAll().any { it }, foreignOk = foreign.awaitAll().any { it })
        }
    }

    private fun tcp(address: InetAddress, timeoutMs: Int): Boolean =
        Socket().use { it.connect(InetSocketAddress(address, PORT), timeoutMs); true }
}
