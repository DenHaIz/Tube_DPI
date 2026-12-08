# Tube DPI для Windows

Обход блокировок YouTube, Discord и Telegram для Windows — без VPN и внешних серверов. Релизы: https://github.com/DenHaIz/Tube_DPI/releases (с версии 0.6; мобильная версия теперь [Tube Player](https://github.com/DenHaIz/Tube_player)).

- **Движок** — `winws2.exe` из zapret2 (WinDivert, весь трафик системы: браузер, Discord, игры). **Стратегии** — из [Flowseal zapret-discord-youtube](https://github.com/Flowseal/zapret-discord-youtube) 2.0.0: приложение само разбирает их `general*.bat`, поэтому новые стратегии работают без изменений кода.
- **Автоподбор и автосмена стратегии:** проверяются www.youtube.com (≥ 48 КБ — видно замедление), превью i.ytimg.com, настоящий видеоузел сети и вход в Discord (шлюз gateway.discord.gg, как у самого Discord, с настоящим пингом); вместе со стратегией подбирается режим обхода для видео (YouTube WS). Рабочая стратегия — та, с которой работает всё. Удачные стратегии запоминаются; автосмена (по умолчанию включена) проверяет YouTube и Discord раз в 3 минуты и при сбое подбирает заново.
- **Прокси для Telegram Desktop** — перенос [tg-ws-proxy](https://github.com/Flowseal/tg-ws-proxy) на Rust: MTProto на 127.0.0.1:1443 через WebSocket, кнопка «Подключить Telegram» настраивает клиент.
- **Интерфейс:** два больших переключателя — «YouTube и Discord» и «Telegram», проверки и выбор стратегии на главном экране. Окно масштабируется и не листается: чем оно больше, тем больше выходит на экран — стратегии, настройки, журнал; на весь экран — три колонки. Темы: как в Windows, светлая, тёмная, OLED. Плавные анимации без нагрузки в фоне.
- **Обновления:** версия — внизу окна; в настройках — проверка и установка обновления в один клик (установщик сверяется с SHA-256 из GitHub) и автообновление (по умолчанию выключено).
- **Трей** в цветах приложения: работает ли обход и с какой стратегией, включение обхода и Telegram, выбор и подбор стратегии, проверка, обновление — без окна. Закрытое окно выгружается, в трее Tube DPI почти не занимает память.
- Запуск вместе с Windows без окна UAC (установленная версия), проверка конфликтов с zapret/GoodbyeDPI, журнал в `%APPDATA%\com.tube.dpi.desktop\tube-dpi.log`. Логотип — лиловый щит с глобусом.
- Стек: Rust + Tauri 2 (окно — WebView2), установщик NSIS. Сторонние компоненты — [THIRD_PARTY.md](THIRD_PARTY.md).

**Установка:** `TubeDPI-X.Y.Z-setup.exe` из релиза или `TubeDPI-X.Y.Z-portable.zip` (распаковать и запустить `TubeDPI.exe`). Нужны права администратора — приложение попросит их само. Windows SmartScreen может предупредить о неизвестном издателе: «Подробнее → Выполнить в любом случае».

**Сборка:**

```powershell
. .\env.ps1
.\scripts\fetch-engine.ps1      # релиз Flowseal с проверкой SHA-256
cd src-tauri
cargo test --lib
cargo tauri build
```

Диагностика без окна (от имени администратора): `TubeDPI.exe --diag <файл>` — каждая стратегия проверками приложения и curl; `TubeDPI.exe --diag-pick <файл>` — автоподбор с журналом в файл.

Подробности для продолжения работы — в [HANDOFF.md](HANDOFF.md).

## Лицензия

Код приложения — GPL-3.0 (как у Tube). zapret2 (bol-van), стратегии Flowseal и tg-ws-proxy (Flowseal) — MIT; WinDivert — LGPLv3/GPLv2; Cygwin — LGPLv3. Подробнее — [THIRD_PARTY.md](THIRD_PARTY.md).
