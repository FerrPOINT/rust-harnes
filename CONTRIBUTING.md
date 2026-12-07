# Contributing

## Начало работы

```bash
git clone git@github.com:FerrPOINT/rust-harnes.git
cd rust-harnes
rustup show   # установит toolchain 1.88.0 из rust-toolchain.toml
```

## Гейты перед коммитом

Cargo запускается только в контейнере `rust:1.88.0-bookworm`:

```bash
just gate
```

## Правила

- Ветки: `feat/*`, `fix/*`, `chore/*`, `test/*`, `docs/*`; перед push —
  `git fetch origin && git rebase origin/main`.
- Коммиты: `type(scope): subject`, английский, императив
  ([Commit Convention](https://github.com/FerrPOINT/services-base/blob/main/docs/COMMIT_CONVENTION.md)).
- Identity: `FerrPOINT <ferrpoint@users.noreply.github.com>`.
- `Cargo.lock` коммитится; PR со сменой манифеста обновляет lockfile.
- Новая зависимость — с обоснованием в PR: что закрывает, лицензия
  (MIT/Apache-2/BSD/ISC — можно; GPL/AGPL в linked-код — нельзя),
  нет ли готовой альтернативы во флоте.
- Один crate — один исполнитель; план работ — [docs/plans/PLAN.md](docs/plans/PLAN.md).
