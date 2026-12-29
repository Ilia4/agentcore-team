# AgentCore Team

Локальный оркестратор разработки на Rust для Codex CLI и Qwen через OpenCode. Проект рассчитан на Windows с WSL2, RTX 4060 и 16 ГБ RAM.

SQLite-доска и CLI управляют проектами, задачами, зависимостями, попытками и ручной приёмкой. На Windows доступны запуск задачи Qwen через OpenCode и планирование через Codex CLI. Команды доски выводят JSON, а адаптеры — JSONL.

## Быстрый запуск

В PowerShell из каталога `agentcore-team` с Rust и инструментами MSVC:

```powershell
cargo build --locked --release
$app = '.\target\release\agentcore-team.exe'
& $app --version
& $app project create 'Demo'
& $app task create 1 'Подготовить API' --profile developer --priority 10 --path 'src/api' --acceptance 'Тесты API проходят'
& $app task confirm 1
& $app task claim 1 --agent qwen --lease-seconds 300
& $app task submit 1 --attempt 1 --agent qwen --report 'Тесты API прошли'
& $app task review 1 --attempt 1 --decision approve
& $app task history 1
```

Числа в примере относятся к новой базе. При наличии данных подставьте ID из ответа `create` и поколение из ответа `claim`. Пустая очередь возвращает `null`.

Windows по умолчанию хранит базу в `%LOCALAPPDATA%\agentcore-team\board.sqlite3`. Для изолированного прогона укажите `--db <путь>` на каждой команде. На Unix используется `$XDG_DATA_HOME/agentcore-team` или `~/.local/share/agentcore-team`. Проверки M01 выполнены на Windows.

## Документация

- [Отчёт M01](docs/m01.md) — реализованные функции, схема SQLite, проверка и замеры release-сборки.
- [M02: локальный агент Qwen](docs/m02.md) — настройка, запуск, возобновление, отмена и результаты измерений.
- [M03: GPT через Codex CLI](docs/m03.md) — авторизация, планирование, импорт и результаты проверок.
- [Отчёт M00](docs/m00.md) — проверка живого запуска и возобновления Codex и OpenCode.
- [Архитектура и план приёмки](docs/architecture.md) — компоненты, контракты, критерии M01–M10 и методика эксперимента.
