# sqa-container

## Validación de commits

Desde la raíz de cada clon, instala el validador y activa el hook local de Git.

```sh
cargo install --version 1.0.3 conventional-commits-check --root "$(git rev-parse --git-common-dir)/commit-check"
git config --local core.hooksPath .githooks
```

Usa `type(scope): descripción`, por ejemplo `feat(watcher): detect file changes`.
El scope es obligatorio. La descripción debe empezar en minúscula, tener como máximo
72 caracteres y terminar sin punto. También se admite `feat(api)!: change response format`.
