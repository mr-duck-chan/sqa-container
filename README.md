# sqa-container

## Arquitectura prevista

El orquestador en Rust correrá en el host. Observará los cambios del proyecto,
coordinará los análisis y permitirá al agente consultar los hallazgos a medida
que estén disponibles.

Cada proyecto tendrá un único contenedor Docker persistente. Todos sus
analizadores compartirán ese contenedor entre ejecuciones para reutilizar
dependencias y cachés sin arrancar un contenedor por cada cambio.

Rust hará una copia inicial del código en un volumen Docker del proyecto.
Después copiará solo los archivos nuevos o modificados y reflejará los
renombrados y las eliminaciones. La sincronización será unidireccional,
del host al volumen. Los analizadores trabajarán sobre la copia sin acceso
directo al directorio de trabajo del agente.

## Cola de trabajos

La biblioteca Rust implementa una `JobQueue` en memoria por proyecto. Cada
`Job` incluye el programa, sus argumentos y el origen de la solicitud.
La cola entrega primero los trabajos de mayor prioridad y respeta el orden
de llegada dentro de cada nivel.

| Prioridad | Origen | Tratamiento de trabajos pendientes |
| --- | --- | --- |
| P0 | A petición del agente | Conserva cada solicitud, aunque se repita. |
| P1 | Desarrollo continuo | Para el mismo programa y argumentos, conserva la generación más reciente en la posición original. |
| P2 | Commit | Omite duplicados con el mismo SHA, programa y argumentos. |
| P3 | Cualquier origen con `background: true` | Aplica la regla de su origen dentro de P3. |

La generación es un contador creciente de cambios del proyecto. La cola solo
ordena trabajos pendientes. Al reiniciar el proceso se pierden. La ejecución
en Docker y la conexión con la CLI aún están pendientes.

## Scheduler

Cada proyecto tiene un `Scheduler` con su propia cola y un límite de trabajos
simultáneos mayor que cero. Tras encolar un trabajo o terminar una ejecución,
el ejecutor debe llamar a `try_start()` hasta que devuelva `None`. Cada llamada
revisa las prioridades y reserva un cupo sin bloquear ni retirar trabajos
que aún no pueden empezar.

El ejecutor debe conservar el `RunningJob` hasta que termine el proceso.
Al soltarlo libera el cupo, incluso si falla el arranque. Un trabajo P3 solo
empieza cuando no hay trabajos activos ni solicitudes de mayor prioridad.
Si luego llega una solicitud P0–P2, puede usar otro cupo disponible. Con un
solo cupo tendrá que esperar porque el scheduler no interrumpe procesos.

## Pruebas

Usamos `rstest` para parametrizar las pruebas de la cola. Cargo lo descarga
como dependencia de desarrollo. Para ejecutar las pruebas con Nextest en macOS:

```sh
brew install cargo-nextest
cargo nextest run
```

También puedes usar `cargo test` sin instalar Nextest.

## Validación de commits

Desde la raíz de cada clon, instala el validador y activa el hook local de Git.

```sh
cargo install --version 1.0.3 conventional-commits-check --root "$(git rev-parse --git-common-dir)/commit-check"
git config --local core.hooksPath .githooks
```

Usa `type(scope): descripción`, por ejemplo `feat(watcher): detect file changes`.
El scope es obligatorio. La descripción debe empezar en minúscula, tener como máximo
72 caracteres y terminar sin punto. También se admite `feat(api)!: change response format`.
