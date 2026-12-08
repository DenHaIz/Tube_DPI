# Tube DPI, Tube Player и Tube

Приложения для YouTube в России — по принципу ByeDPI / zapret, без внешних серверов.

## Tube DPI для Windows (`desktop`)

С версии 0.6 релизы https://github.com/DenHaIz/Tube_DPI/releases — это **Tube DPI для Windows**. Мобильная версия теперь Tube Player.

- **Движок** — `winws2.exe` из zapret2 (WinDivert, весь трафик системы: браузер, Discord, игры). **Стратегии** — из [Flowseal zapret-discord-youtube](https://github.com/Flowseal/zapret-discord-youtube) 2.0.0: приложение само разбирает их `general*.bat`, поэтому новые стратегии работают без изменений кода.
- **Автоподбор и сторож** как в Android-версии: проверяются www.youtube.com (≥ 48 КБ — видно замедление), превью i.ytimg.com и настоящий видеоузел сети, удачные стратегии запоминаются; сторож раз в минуту проверяет YouTube и при сбое подбирает заново.
- **Прокси для Telegram Desktop** — перенос [tg-ws-proxy](https://github.com/Flowseal/tg-ws-proxy) на Rust: MTProto на 127.0.0.1:1443 через WebSocket, кнопка «Подключить Telegram» настраивает клиент.
- **Простой интерфейс:** на главном экране два больших переключателя — «YouTube и Discord» и «Telegram», состояние проверок и выбор стратегии. Всё остальное — в настройках (шестерёнка): запуск вместе с Windows, автопочинка, обновления, а в свёрнутых разделах — «Дополнительно» (обход для видео YouTube WS, игры, обход по IP), «Списки сайтов», «Журнал», «О программе».
- Трей, запуск вместе с Windows без окна UAC, проверка конфликтов с zapret/GoodbyeDPI, проверка обновлений. Логотип — пастельно-фиолетовый щит с глобусом.
- Стек: Rust + Tauri 2 (окно — WebView2), установщик NSIS. Сторонние компоненты — `desktop/THIRD_PARTY.md`.

**Установка:** `TubeDPI-X.Y.Z-setup.exe` из релиза или `TubeDPI-X.Y.Z-portable.zip` (распаковать и запустить `TubeDPI.exe`). Нужны права администратора — приложение попросит их само. Windows SmartScreen может предупредить о неизвестном издателе: «Подробнее → Выполнить в любом случае».

Сборка: `. .\env.ps1`, затем `desktop\scripts\fetch-engine.ps1` (скачивает релиз Flowseal и проверяет SHA-256) и `cd desktop\src-tauri; cargo tauri build`.

## Android

- **Tube Player** (`client`) — свой лёгкий клиент YouTube со встроенным обходом DPI: VPN не нужен, работает рядом с любым VPN. Интерфейс и жесты как в YouTube (телефон и планшет — стоя и боком, на планшете боком управление в панели у правого края; Android TV — управление пультом), плавный переход во весь экран, удержание справа — ×2, без рекламы, SponsorBlock, дизлайки, комментарии, лайки, фон, PiP, плавающее окно и мини-плеер с видео, выбор качества и скорости, сортировка видео канала и фильтр по датам, HD-превью, AMOLED-тема, история и подписки без аккаунта; вход в Google — по желанию; обновление ленты потягиванием вниз; названия, даты и просмотры — на языке приложения (русский или английский); обход сам подбирает стратегию за секунды и следит за видео (сбой — сразу замена), распознаёт «белый список» мобильной сети и честно о нём сообщает; «Для вас» каждый раз по-новому; при проверке YouTube «подтвердите, что вы не бот» видео открывается запасными клиентами; самообновление с GitHub и зеркал. Релизы: https://github.com/DenHaIz/Tube_player/releases
- **Tube** (`app`) — локальный VPN, который пускает через обход только выбранные приложения (YouTube, ReVanced, Morphe). Релизы: https://github.com/DenHaIz/Tube_DPI/releases

## Tube

```
YouTube / ReVanced / Morphe ─► TUN (VpnService, только выбранные приложения)
   ─► hev-socks5-tunnel ─► SOCKS5 127.0.0.1:<свободный порт> ─► byedpi (desync) ─► интернет
```

- **Только выбранные приложения** идут через туннель (`addAllowedApplication`), остальные — напрямую.
- **Автозапуск с YouTube**: служба спецвозможностей видит только имя приложения на экране; включает обход при открытии клиента и выключает через N минут после ухода (не выключает, пока идёт фоновое воспроизведение).
- **Автоподбор стратегии**: ~80 вариантов (свой список + набор ByeByeDPI), каждый — в отдельном процессе byedpi на своём порту; проверяются `www.youtube.com` (> 64 КБ, видно замедление), `i.ytimg.com` и настоящий видеоузел сети `rrN---sn-….googlevideo.com` — и полным TLS, и ClientHello как у Chrome/YouTube (Kyber, ~1.8 КБ). Результаты хранятся по сетям, сторож меняет сломавшуюся стратегию (выбранную вручную не трогает). В Tube Player кнопка обхода на главном экране открывает лист с выключателем обхода и всеми стратегиями — выбрать можно прямо там.
- **DNS через DoH**: с февраля 2026 youtube.com не резолвится через национальный DNS. Туннель отвечает приложениям сам (mapdns), а byedpi резолвит имена через DNS-сервер Tube на 127.0.0.1, который ходит в DoH Google/Cloudflare по IP (`getaddrinfo` подменён при линковке, см. `core-byedpi/src/main/cpp/tube_dns.c`).
- **Техники Flowseal zapret-discord-youtube** перенесены в пределах byedpi без root: фейковые ClientHello google.com / vk.com / gosuslugi.ru и QUIC Initial из zapret (`assets/fake`), multisplit, hostfakesplit-аналог, фейковый SNI на выбор. Не переносятся без root: seqovl, badseq, ts-fooling, autottl.
- **QUIC** по умолчанию запрещён (`byedpi -U`) — YouTube уходит на TCP.
- Плитка в шторке, ярлык «YouTube через Tube», RU/EN, светлая/тёмная тема, стекло из Woody.

### Android TV

Tube Player работает и на Android TV / Google TV (Android 8+): тот же APK сам включает управление пультом — значок с баннером на главном экране ТВ, вкладки в боковой панели, подсветка выбранного элемента, видео сразу во весь экран (ОК — пауза, ←/→ — перемотка, удержание — быстрее, ↑/↓ — кнопки, «назад» — выход), кнопки медиа пульта. Для слабых приставок — вывод видео через SurfaceView, запасной декодер и меньший буфер. С версии 0.5 ТВ-режим входит в обычный релиз.

## Модули

| Модуль | Что внутри |
|---|---|
| `core-byedpi` | byedpi (submodule) → исполняемый `libbyedpi.so`; `ByeDpiProcess`, `StrategyArgs`, `Strategies`, `StrategyTester` |
| `core-tunnel` | hev-socks5-tunnel (submodule, ndk-build) + JNI `TProxyService`, `TunnelConfig` |
| `core-strategy` | подбор стратегии, сторож, результаты по сетям — общие для обоих приложений |
| `core-update` | обновления из релизов GitHub и зеркал с проверкой SHA-256 и подписи — общие для обоих приложений |
| `core-ui` | тема, стекло, компоненты (порт из Woody) |
| `app` | Tube: VPN-сервис, автозапуск, плитка, экраны |
| `client` | Tube Player: NewPipeExtractor, Media3 (DASH), OkHttp через встроенный byedpi, SponsorBlock, вход в Google |

byedpi собирается исполняемым файлом, а не библиотекой: у него глобальное состояние, поэтому каждый экземпляр — отдельный процесс (`packaging.jniLibs.useLegacyPackaging = true`, чтобы файл распаковывался в `nativeLibraryDir`).

## Сборка

Тулчейн общий с Woody: `.toolchain` — junction на `..\Android TODO\.toolchain` (создаётся `env.ps1`). Путь без пробелов обязателен: ndk-build ломается на пробеле, а 8.3-имена Gradle разворачивает обратно.

```powershell
git submodule update --init --recursive
. .\env.ps1
.\gradlew.bat testDebugUnitTest                  # логика и переходы плеера (Robolectric)
.\gradlew.bat :app:testDebugUnitTest -Pscreenshots   # скриншоты → app\build\outputs\roborazzi
.\gradlew.bat :app:lintDebug :app:assembleRelease
.\gradlew.bat :client:testDebugUnitTest -Pscreenshots   # скриншоты Tube Player (и ТВ: tv_*)
.\gradlew.bat :client:lintDebug :client:assembleRelease   # тот же APK — телефон, планшет и Android TV
```

Подробности для продолжения работы — в [HANDOFF.md](HANDOFF.md).

Release подписан debug-ключом общего тулчейна (`.toolchain/android-user-home/debug.keystore`) — не терять, иначе обновление не встанет поверх. Готовится переход на свой ключ (`keys/tube-release.jks`, не в git) со сменой ключа APK Signature Scheme v3: подпись — `tools/sign-release.ps1`, пароль вводит владелец; подробности — в HANDOFF, «Смена ключа подписи».

Логотип: `python -I tools/pixel_logo.py` (превью) и `python -I tools/pixel_logo.py android app/src/main/res`.

## Ограничения

- При «белых списках» мобильных операторов (фактическое отключение интернета) DPI-обход не помогает.
- С ноября 2026 у части провайдеров (ТТК, Ростелеком, Дом.ру) тормозят видео, которых нет в кэше GGC провайдера: это не DPI, стратегии тут не помогают.
- Одновременно в Android может работать только один VPN.
- Android 13+ для APK не из магазина: перед включением службы спецвозможностей нужно «Сведения о приложении → ⋮ → Разрешить ограниченные настройки».

## Лицензия

GPL-3.0. NewPipeExtractor (TeamNewPipe) — GPL-3.0; SponsorBlock и Return YouTube Dislike — открытые API сообществ. byedpi (hufrea) и hev-socks5-tunnel (heiher) — MIT; фейковые пакеты из zapret (bol-van) — MIT; набор стратегий из ByeByeDPI (romanvht) — GPL-3.0.
