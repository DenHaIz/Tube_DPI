package com.tube.byedpi

import kotlinx.coroutines.runBlocking
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test
import java.net.InetAddress

class WhitelistTest {

    private val ru = InetAddress.getByAddress(byteArrayOf(77, 88, 55, 88))
    private fun resolveRu(host: String) = listOf(ru)
    private fun isForeign(a: InetAddress) = a.hostAddress in Whitelist.Foreign

    @Test
    fun detectsWhitelistOnlyWhenDomesticWorksAndForeignDoesNot() = runBlocking {
        // Белый список: российские сайты соединяются, зарубежные адреса — нет.
        assertTrue(Whitelist.check(connect = { a, _ -> !isForeign(a) }, resolve = ::resolveRu).whitelisted)
        // Обычная сеть (YouTube режут по имени в TLS): зарубежные адреса соединяются.
        assertFalse(Whitelist.check(connect = { _, _ -> true }, resolve = ::resolveRu).whitelisted)
        // Хватает одного зарубежного адреса.
        assertFalse(Whitelist.check(connect = { a, _ -> !isForeign(a) || a.hostAddress == "1.1.1.1" }, resolve = ::resolveRu).whitelisted)
        // Связи нет совсем — это не белый список.
        assertFalse(Whitelist.check(connect = { _, _ -> false }, resolve = ::resolveRu).whitelisted)
        // Системный DNS не отвечает — тоже не белый список (не на что опереться).
        assertFalse(Whitelist.check(connect = { a, _ -> !isForeign(a) }, resolve = { error("no dns") }).whitelisted)
    }
}
