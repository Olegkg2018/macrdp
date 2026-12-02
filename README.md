# macrdp — безкоштовний RDP-сервер для macOS

Дозволяє підключатися до Mac із Windows **штатним клієнтом «Підключення до віддаленого робочого стола» (mstsc.exe)** — нічого ставити на Windows не потрібно.
Побудований на [IronRDP](https://github.com/Devolutions/IronRDP) (Apache-2.0). Ліцензія: MIT OR Apache-2.0.

**Статус: перша версія.** Картинка + миша + клавіатура, вхід через NLA (CredSSP) з логіном і паролем. Без звуку, буфера обміну і файлів. Кодек — бітмапи RDP 6.0 (без H.264), тому на повільних каналах плавність середня.

## Встановлення на Mac
1. Збірка: `cargo build --release` (потрібні Rust і Xcode Command Line Tools) або готовий бінарник із GitHub Actions (`.github/workflows/build.yml`, артефакт `macrdp-universal`).
2. `macrdp init --user ІМ'Я` — задайте пароль (≥ 12 символів). Буде створено `~/Library/Application Support/macrdp/{config.toml,cert.pem,key.pem}` (права 0600) і показано відбиток сертифіката.
3. Дозволи: «Системні параметри → Приватність і безпека» → **Запис екрана** та **Універсальний доступ** для програми, яка запускає `macrdp` (Термінал або `macrdp`).
4. `macrdp run`. За замовчуванням слухає лише `127.0.0.1:3389`.
5. Автозапуск: `macrdp launch-agent > ~/Library/LaunchAgents/ua.macrdp.plist && launchctl load ~/Library/LaunchAgents/ua.macrdp.plist` (дозволи з п. 3 видайте і для `macrdp`).

## Доступ через інтернет — тільки через VPN або SSH-тунель
Порт RDP не можна виставляти в інтернет. Два варіанти:

**А. Зворотний SSH-тунель через ваш сервер `relay`** (на `relay` має бути `GatewayPorts no`, слухає лише loopback):
- на Mac: `ssh -N -R 13389:127.0.0.1:3389 user@relay` (для постійної роботи — `autossh`)
- на Windows: `ssh -N -L 13389:127.0.0.1:13389 user@relay`, потім mstsc → `localhost:13389`

**Б. WireGuard** між Mac і Windows: `macrdp run --bind <адреса Mac у VPN>`; mstsc → адреса Mac у VPN.

## Підключення з Windows
mstsc.exe → комп'ютер `localhost:13389` (або адреса VPN) → логін і пароль із `macrdp init`. При першому підключенні звірте відбиток сертифіката з виводом `macrdp fingerprint`.
Клавіші: Win → Command, Alt → Option, Ctrl → Control (Ctrl+C у Mac — це Control+C; для копіювання використовуйте Win+C).

## Безпека
- Слухає loopback; `--bind` на інший інтерфейс друкує попередження.
- NLA, пароль у `config.toml` з правами 0600 (NTLM потребує його на сервері).
- 5 невдалих спроб з однієї IP за 15 хв → блок; одна активна сесія; при відключенні клієнта відпускаються затиснуті модифікатори.
- Пароль ніколи не пишеться в журнал.

## Розробка
`cargo test`; `macrdp run --synthetic` — тестове джерело кадрів без macOS і без дозволів.
