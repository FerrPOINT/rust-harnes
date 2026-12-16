# Образ Rust Harness для Fleet

Fleet передаёт файлы поколения в `/etc/dsh`, установленные skills в
`/pdlc-kit/skills`, рабочую область в `/workspace` и данные профиля в `/data`.
Контейнер запускается от UID и GID 1000. Rust читает
[`/etc/dsh/fleet.json`](../../contracts/fleet/deployment.json) и
`/etc/dsh/agent.patch.yml`. В описании поколения указаны ревизия, модель,
список разрешённых переменных окружения и SHA-256 политик. Patch задаёт
роль и каталог skills. Секреты передаются при запуске.

Fleet выбирает подписанный маршрут AI Hub или прямой OpenAI Chat Completions
через описание поколения. Для прямого маршрута Fleet передаёт
`DSH_MODEL_API_KEY` и HTTPS-адрес модели. Fleet проверяет готовность через HTTP.
Контракт описан в [документации сервера](../../crates/dsh-sdk-server/README.md#fleet-httpsse).

Для запуска профиля с собственными MCP-серверами существует
[`--profile fleet --config`](../../crates/dsh-cli/README.md#mcp-серверы).
Операторский TOML располагается вне рабочей области. Текущий генератор
Fleet Control передаёт через дескриптор поколения модель, персону и skills.
Настройки `[[mcp]]` читаются из явно выбранного TOML.

Локальные подагенты обычного запуска и рабочего назначения используют
модель, персону, skills и рабочую область своего поколения. Их журналы
сохраняются в том же каталоге данных профиля. Остановка запуска Fleet
закрывает и активные дочерние ходы.

## Сборка

Соберите `dsh-rs` через `cargo build --release --locked -p dsh-cli` и проверьте
полученный бинарный файл для Linux amd64 на целевой ревизии Rust.
Передайте выпущенные и проверенные образы PDLC по digest и каталог с проверенным
`dsh-rs`. Команда предполагает, что переменные содержат соответствующие ссылки
на образы, путь к каталогу, Git SHA и тег кандидата.

```sh
docker buildx build --platform linux/amd64 --load \
  --build-context "dsh-native=$DSH_NATIVE_DIR" \
  --build-context "fleet-cli-source=docker-image://$FLEET_CLI_IMAGE" \
  --build-context "workspace-operator-runtime=docker-image://$WORKSPACE_OPERATOR_IMAGE" \
  --build-context "research-cli-source=docker-image://$FLEET_CONTROL_CLI_IMAGE" \
  --build-arg "SOURCE_REVISION=$DSH_SOURCE_REVISION" \
  -f deploy/fleet/Dockerfile -t "$DSH_FLEET_IMAGE" deploy/fleet
```

Для поставки сохраните SHA бинарного файла, digest образа и digest всех трёх
образов с CLI и оператором. При локальной квалификации CI-зависимости можно
передать из проверенного OCI layout по digest манифеста. В квитанции укажите
исходный образ, слои и контрольные суммы установленных файлов. Сборка
контейнера проверяет команды Tracker, Forge, Wiki, Workflow, Fleet и
оператора рабочего каталога под UID 1000.
[Форматы контекстов Docker Buildx](https://docs.docker.com/reference/cli/docker/buildx/build/#additional-build-contexts).

## Подготовка данных

Rust хранит сессии и вложения профиля в `/data/rust-sessions`. Перед сменой
образа на существующем профиле остановите запись в прежний каталог и выполните
[`import-sessions`](../../crates/dsh-cli/README.md#импорт-журналов-сессий) в
`/data/rust-sessions`. Передайте исходное хранилище вложений, если профиль
его использовал. Сверьте результат импорта и доступность сессий на согласованном
стенде. При первом запуске с прежним каталогом `/data/sessions` Rust требует
подготовленный каталог миграции.
