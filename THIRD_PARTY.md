# Сторонние компоненты Tube DPI

| Компонент | Что используется | Лицензия |
|---|---|---|
| [zapret2](https://github.com/bol-van/zapret2) (bol-van) | движок `winws2.exe`, Lua-скрипты `zapret-lib.lua`, `zapret-antidpi.lua` | MIT, © 2016-2026 bol-van |
| [zapret-discord-youtube](https://github.com/Flowseal/zapret-discord-youtube) (Flowseal), 2.0.0 (коммит 25e5ea9) | стратегии `general*.bat`, списки `lists/`, фейки `bin/*.bin`, `blobs.lua`, `wssize-*.lua` | MIT, © 2024-2026 Flowseal |
| [tg-ws-proxy](https://github.com/Flowseal/tg-ws-proxy) (Flowseal) | алгоритм прокси Telegram, перенесён на Rust (`src-tauri/src/tgproxy.rs`) | MIT, © 2026 Flowseal |
| [WinDivert](https://reqrypt.org/windivert.html) (basil00) | `WinDivert.dll`, `WinDivert64.sys` без изменений | LGPLv3 / GPLv2 |
| [Lucide](https://lucide.dev) | значки интерфейса (контуры в `ui/index.html`) | ISC, © Lucide Contributors |
| Cygwin | `cygwin1.dll` (среда выполнения `winws2.exe`) | LGPLv3 |

Файлы движка поставляются без изменений; `desktop/scripts/fetch-engine.ps1` скачивает их из релиза Flowseal и проверяет SHA-256.
