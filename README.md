# sqa-container

## Gestionar un laboratorio

Consulta los comandos con `cargo run -- --help` o la sintaxis de uno concreto
con `cargo run -- run --help`. En `run` y `watch`, el separador `--` antes del
programa es obligatorio, incluso si omites el directorio.

Con Docker activo y `youki` registrado, ejecuta desde este repositorio:

```sh
cargo run -- start /ruta/al/proyecto
cargo run -- sync /ruta/al/proyecto
cargo run -- run /ruta/al/proyecto -- node --version
cargo run -- status /ruta/al/proyecto
cargo run -- stop /ruta/al/proyecto
```

Si omites la ruta se usa el directorio actual. Bollard se conecta al motor
Docker y solicita `youki` explícitamente. Si falta, el arranque falla.
`start` crea o reutiliza un contenedor por ruta canónica con límites de
1 CPU y 2 GiB de RAM. Docker monta un volumen propio en `/workspace`.
`stop` conserva el contenedor y sus datos.

Tras arrancar, `start` (y `s` en el panel) sincroniza el proyecto y, si tiene
`package.json`, instala sus dependencias con
`bun install --no-save --ignore-scripts`. Bun lee los lockfiles de npm, Yarn,
pnpm y Bun. No deja un lockfile nuevo ni ejecuta los scripts de instalación
de los paquetes. `node_modules` queda en el volumen del laboratorio. Después,
`bun prune` quita de `node_modules` los paquetes que el proyecto ya no pide; si no
puede, `start` avisa y sigue. `check` y `check --watch` también instalan si falta
`node_modules`, por ejemplo en un laboratorio creado antes de esta función. Si
cambias las dependencias, repite `start`.

### Analizar con Oxlint, jscpd, Knip, Secretlint y Bun

Usa `check` para iniciar o reutilizar el laboratorio, sincronizar el proyecto y
ejecutar, en orden, Oxlint, jscpd (código duplicado), Knip (archivos, exports y
dependencias sin usar), Secretlint (secretos en el código), la auditoría de
dependencias de Bun, el script `test` del proyecto, el peso de las dependencias,
los límites de React Server Components, el build y una prueba de carga. Añade `--watch` para
repetir el análisis al editar.
Con el directorio omitido se usa el actual.

```sh
cargo run -- check /ruta/al/proyecto
cargo run -- check /ruta/al/proyecto --watch
cargo run -- check /ruta/al/proyecto --type-check
cargo run -- check /ruta/al/proyecto --type-check --watch
cargo run -- check /ruta/al/proyecto --only oxlint,knip
cargo run -- check /ruta/al/proyecto --skip load,test
```

`--only` y `--skip` aceptan los nombres de la tabla de abajo, además de `oxlint` y
`jscpd`, y no se combinan entre sí. Con `--watch` se omiten `audit`, `test`, `deps`,
`build` y `load`, que son lentos o no dependen del código editado; sus hallazgos anteriores
se conservan. Para repetir alguno al guardar, nómbralo con `--only`.

Por defecto, `check` ejecuta el análisis rápido. Con `--type-check`, Oxlint
usa tsrs para activar las reglas que requieren tipos y emitir diagnósticos
de TypeScript en los archivos que analiza. Ambos modos publican sus
resultados en `findings`. SQA omite `node_modules` al sincronizar; las
dependencias se instalan en el laboratorio con `start` (ver abajo).

jscpd publica cada clon como dos advertencias, una en cada copia, con la regla
`exact` (u otro tipo de clon) y la ubicación de la otra copia en el mensaje.
El laboratorio incluye `sqa-jscpd`, que ejecuta jscpd e imprime su informe
JSON. Omite `node_modules`, `dist`, `build`, `out`, `coverage`, las carpetas ocultas
(como `.next`) y los archivos JSON, SQL y YAML, cuya repetición
suele ser datos o configuración, y los archivos de pruebas (`*.test.*`, `*.spec.*`,
`test/`, `tests/`, `__tests__/`), donde repetir la preparación mantiene cada prueba
legible. Para la salida normal de consola, usa
`run -- jscpd .`.

Si el proyecto usa shadcn/ui, `check` descarta los hallazgos de la carpeta de sus
componentes (`aliases.ui` de `components.json`, o `aliases.components` + `/ui`),
salvo los de Secretlint. El alias `@/` o `~/` se busca en `src/` y luego en la raíz.

| Analizador | Hallazgos |
| --- | --- |
| `knip` | Un aviso por archivo, export o dependencia sin usar; la regla es el tipo de problema. Usa la configuración de Knip del proyecto si existe. |
| `secretlint` | Un error por secreto, con la regla de `preset-recommend` que lo detectó. El mensaje oculta el secreto. Omite los archivos de pruebas (`*.test.*`, `*.spec.*`, `test/`, `tests/`, `__tests__/`), además de lo que indique el `.secretlintignore` del proyecto. `.env` nunca se sincroniza. |
| `audit` | Una entrada en `package.json` por aviso de seguridad; `high` y `critical` son errores. Copia el `package.json` y el lockfile del proyecto a un directorio temporal, genera allí un `bun.lock` y ejecuta `bun audit`. Necesita red. No admite workspaces. |
| `deps` | Avisos en `package.json` para cada dependencia de producción que ocupa más de 10 MB en `node_modules` y para cada paquete listado en `dependencies` o `devDependencies` que está instalado en varias versiones. |
| `rsc` | En cada archivo con `"use client"`: un error por importar `server-only` o un módulo de Node (`fs`, `node:path`...), un aviso por importar un paquete de más de 10 MB (`import type` no cuenta en ninguno de los dos) y un aviso si no usa hooks, eventos (`on*=`), APIs del navegador, `createContext`, componentes de clase ni `ssr: false`, ni reexporta otro módulo. Busca con expresiones regulares, no con un parser. Omite `node_modules`, `dist`, `build`, `out`, `coverage` y las carpetas ocultas. |
| `build` | Ejecuta `bun run build` si el proyecto define el script. Su salida va a la terminal. Si falla, publica un error en `package.json`, que distingue la falta de memoria (el laboratorio tiene 2 GiB). Si necesita variables de entorno, ponlas en `.env.sqa` (ver abajo). Lo que genera queda solo en el laboratorio. |
| `load` | Si el proyecto define el script `start`, lo ejecuta con `PORT=3000` y `NODE_ENV=production`, espera hasta 60 s a que escuche y lanza autocannon contra `GET /` durante 10 s con 10 conexiones. Imprime req/s y p99 en la terminal. No se ejecuta si `build` falló en el mismo `check`, y conserva sus hallazgos anteriores. Con `--skip build` o `--only load` mide la última compilación, que puede ser antigua. Avisa si no arranca (por ejemplo, falta compilar), si el puerto ya está ocupado, si hay errores o respuestas fuera de 2xx, o si sirve menos de 100 req/s. El servidor y autocannon comparten la CPU del laboratorio, así que la cifra sirve para comparar entre ejecuciones, no como capacidad real. |
| `test` | Ejecuta `bun run test` si el proyecto define el script (salvo el `no test specified` de `npm init`). Su salida va a la terminal; si falla, publica un error en `package.json`. |

Cada analizador imprime una línea de resumen JSON con su nombre, generación,
archivos analizados (`null` en Knip, la auditoría, las pruebas, `deps`, `build` y `load`), errores y
advertencias. `check` termina con 1 si algún analizador publica errores nuevos
(`new_errors`) o falla, y con 0 en otro caso. Sin línea base, todos los errores son nuevos.

#### Variables de entorno

`.env` nunca llega al laboratorio, porque el build ejecuta código de tus dependencias y
tiene acceso a la red. Si `build`, `load` o `test` necesitan variables, crea `.env.sqa` en
la raíz del proyecto:

```sh
cp .env.example .env.sqa
```

SQA pasa sus variables solo a esos tres analizadores y no copia el archivo al
laboratorio. `run` y `watch` no las reciben. Suele bastar con valores falsos que tengan el
formato correcto. Si el build consulta un servicio, usa credenciales de desarrollo, nunca
de producción, y comprueba que `.gitignore` incluya `.env.sqa`: los valores pueden acabar
en los archivos compilados (por ejemplo, `NEXT_PUBLIC_*`) o en la salida que guarda
`results`. Para un servicio de tu equipo, usa `host.docker.internal` en vez de `localhost`
(probado con Colima). Admite comillas y valores de varias líneas, pero no expande `$VAR`.
No puede ser un enlace simbólico.

#### Línea base

En un proyecto con deuda, acepta los hallazgos del último análisis para que `check`
falle solo por los errores que aparezcan después:

```sh
cargo run -- check /ruta/al/proyecto
cargo run -- baseline /ruta/al/proyecto
cargo run -- findings /ruta/al/proyecto --new
```

`baseline` reemplaza la línea base anterior y no necesita Docker. Acepta todo lo que
muestra `findings`, salvo los secretos; revísalo antes. Si usas `--type-check`,
créala tras un `check --type-check`. Cada hallazgo se reconoce por analizador, archivo,
severidad, regla y mensaje, no por línea, así que mover código no lo vuelve nuevo, pero
renombrar el archivo sí. Si aparece otra copia idéntica en el mismo archivo, cuenta como
nueva, aunque la línea indicada puede ser la de la copia antigua. Vuelve a ejecutar
`baseline` tras corregir hallazgos para que no se acepten si reaparecen.

Un secreto hace fallar `check` hasta que lo quites o lo excluyas, aunque una versión
anterior de SQA lo aceptara: `findings` no guarda su valor, así que otro del mismo tipo en
el mismo archivo parecería el aceptado. Si es un falso positivo, exclúyelo en su línea:

```js
const token = "..."; // secretlint-disable-line @secretlint/secretlint-rule-github -- ejemplo
```

La regla es `@secretlint/secretlint-rule-` más la `rule` que muestra `findings`, y el
comentario cubre cualquier secreto de esa regla en la línea. Para excluir la línea siguiente,
usa `secretlint-disable-next-line`; para un valor de varias líneas, como una clave privada,
`secretlint-disable` antes y `secretlint-enable` después, con la misma regla. En comentarios
`/* */` escribe siempre `-- motivo` tras la regla: si falta en `secretlint-enable`, el resto
del archivo queda sin revisar.

Si el archivo no admite comentarios, como un JSON, añade su ruta al `.secretlintignore` de la
raíz del proyecto, que lo excluye entero. Empieza la ruta con `/`, o excluirás también los
archivos con ese nombre en otras carpetas, y escapa los corchetes: `/app/\[id\]/datos.json`.
Incluye la carpeta del build en `.gitignore`, porque el build puede copiar el valor sin el
comentario.

Consulta los hallazgos guardados desde otra terminal, incluso sin Docker:

```sh
cargo run -- findings /ruta/al/proyecto
cargo run -- findings /ruta/al/proyecto --severity error
cargo run -- findings /ruta/al/proyecto --file src/auth.ts --severity warning
cargo run -- findings /ruta/al/proyecto --summary
cargo run -- findings /ruta/al/proyecto --new
```

Los filtros se combinan y también se aplican al resumen. Cada hallazgo indica
analizador, ruta relativa, línea, columna, severidad, regla, mensaje y
generación. La regla o la ubicación pueden ser `null` si Oxlint las omite.
El resumen suma todos los analizadores. Cada uno numera sus generaciones por
separado; el resumen muestra la más alta, o `generation: null` antes del
primer informe válido.

Cada `check` completo reemplaza los hallazgos anteriores en una transacción
SQLite, incluso cuando el proyecto queda limpio. La generación de análisis
persiste por proyecto entre sesiones. Un informe incompleto, inválido o
superado por una ejecución más reciente no reemplaza el último válido.
El límite de 64 KiB de `results` solo afecta la vista previa del historial.
Los hallazgos se extraen del informe completo y pueden contener código sensible.
Los comandos genéricos `run` y `watch` conservan su salida original y no
actualizan `findings`.

### Herramientas del laboratorio

| Archivo | Función |
| --- | --- |
| [tools/package.json](tools/package.json) | Fija las versiones de Oxlint, jscpd, tsrs, Knip, autocannon y Secretlint con su `preset-recommend`. |
| [tools/bun.lock](tools/bun.lock) | Fija las dependencias que instala Bun con `--frozen-lockfile`. |
| [tools/oxlint/.oxlintrc.json](tools/oxlint/.oxlintrc.json) | Activa `correctness` y `perf` como advertencia con los plugins Unicorn, TypeScript, OXC, React y React Perf (props con objetos, arrays, funciones o JSX nuevos en cada render). |
| [tools/bin/sqa-deps.cjs](tools/bin/sqa-deps.cjs) | Script del analizador `deps`. |
| [tools/bin/sqa-rsc.cjs](tools/bin/sqa-rsc.cjs) | Script del analizador `rsc`. |
| [tools/bin/sqa-env.cjs](tools/bin/sqa-env.cjs) | Pasa las variables de `.env.sqa` a `build`, `load` y `test`. |
| [tools/bin/sqa-build.cjs](tools/bin/sqa-build.cjs) | Script del analizador `build`. |
| [tools/bin/sqa-load.cjs](tools/bin/sqa-load.cjs) | Script del analizador `load`. |

El [Dockerfile](crates/sqa-docker/Dockerfile) fija la versión de Bun e instala
las herramientas en `/opt/sqa`. Copia las reglas de SQA a `/.oxlintrc.json`,
fuera del volumen del proyecto. Si el proyecto incluye su propio
`.oxlintrc.json`, Oxlint usa esa configuración más cercana.

Para actualizar cualquiera de estas herramientas, fija la nueva versión en `tools/package.json` y
ejecuta `bun install --lockfile-only --ignore-scripts` desde `tools/` con la
misma versión de Bun que fija el Dockerfile; otras versiones pierden el campo
`libc` del lockfile.
Vuelve a compilar SQA tras cambiar cualquiera de estos archivos. El binario
incluye solo el Dockerfile y los archivos de la tabla como contexto de
construcción. SQA reutiliza la imagen por etiqueta de Node y huella de esos
archivos. La primera construcción requiere acceso al registro de
imágenes y a npm.

### Supervisar varios proyectos

`start` registra la ruta canónica del proyecto en
`$XDG_STATE_HOME/sqa-container/projects`. `dashboard` lista todos los
proyectos registrados con su estado, CPU (porcentaje de un núcleo), RAM sin
caché de archivos y los hallazgos del último análisis. Se actualiza cada 2 s.

```sh
cargo run -- dashboard
```

Para añadir un proyecto sin iniciar su laboratorio, usa `register`. Repetirlo
no duplica la entrada. Abre de nuevo el panel para ver los proyectos nuevos.

```sh
cargo run -- register /ruta/al/proyecto
cargo run -- register
```

Elige un proyecto con `↑`/`↓` o `j`/`k`. `s` inicia, `x` detiene y `c`
sincroniza y ejecuta todos los analizadores de `check`, con la salida en el panel inferior. Se
ejecuta una acción a la vez. `t` hace lo mismo que `c` con `--type-check`,
para ver también los diagnósticos de TypeScript de tsrs. `q` sale.
La rueda del ratón, `RePág` y `AvPág` desplazan la salida. `m` desactiva el ratón
en el panel para que puedas seleccionar y copiar texto; púlsala otra vez para reactivarlo.

Tras el resumen de `c` (`analizador · archivos · errores · avisos`, en colores, una línea por analizador), el panel
lista cada hallazgo como `severidad archivo:línea:columna mensaje regla`,
coloreado por severidad, según el nivel del proyecto:
`summary` (solo el resumen), `errors` (por defecto) o `all`. `l` cambia el
nivel del proyecto elegido y lo guarda en
`$XDG_STATE_HOME/sqa-container/profiles.json`, que también puedes editar:

```json
{ "/ruta/al/proyecto": "all" }
```

`d` elimina el proyecto elegido. Pide confirmación: `s` confirma y `n` cancela.
Borra el contenedor del laboratorio, su volumen, la ruta en el registro y el nivel
guardado. Conserva la carpeta del proyecto y su historial SQLite.

Usa `d` antes de mover o borrar la carpeta de un proyecto. Si la carpeta ya no existe
al abrir el panel, `d` no funciona: edita el archivo de registro para quitar su ruta.
En ese caso, el contenedor y el volumen siguen en Docker.

### Sincronizar el código

Con el laboratorio activo, ejecuta `sync` para copiar el estado actual del
proyecto a `/workspace/live`, incluidos los cambios sin commit. Repite el
comando tras editar. Cada ejecución lee los archivos y compara sus huellas
SHA-256 y permisos de ejecución. Solo transfiere el contenido nuevo o
modificado. Un renombrado cuenta como una copia y una eliminación.

SQA respeta `.gitignore` y omite enlaces simbólicos, `node_modules`, `.git`,
`.beads`, `.codegraph`, `.env`, `.env.*`, `.npmrc`, `.ssh` y `.aws`. Excluye
otros secretos del proyecto mediante `.gitignore` antes de sincronizar.

Si el proyecto es una subcarpeta de un repositorio, también se aplican los
`.gitignore` de las carpetas superiores hasta la raíz del repositorio, salvo
dentro de los submódulos del proyecto. Si un archivo ya copiado pasa a estar
excluido, el siguiente `sync` lo elimina del laboratorio. Si las reglas excluyen
todos los archivos del proyecto, `sync` falla y no cambia el laboratorio.

El host es la fuente de los cambios. SQA restaura los archivos gestionados
que se modifiquen en el laboratorio y solo elimina los que copió previamente.
Conserva los archivos generados allí y avisa si hay un conflicto de nombres.
Cada volumen admite una sincronización a la vez. Si un trabajo está en curso,
`sync` falla sin modificar el laboratorio. Vuelve a intentarlo cuando termine.

### Ejecutar trabajos

Usa `run [directorio] -- programa [argumentos...]` después de `start` y `sync`.
Por ejemplo, para ejecutar las pruebas integradas de Node en la copia actual:

```sh
cargo run -- run /ruta/al/proyecto -- node --test
```

El comando se ejecuta en `/workspace/live` con los argumentos literales,
transmite stdout y stderr por separado y devuelve el código de salida.
Si hay una sincronización en curso, espera a que termine. Los cambios del
host posteriores al último `sync` requieren otra sincronización explícita.
Los trabajos comparten el volumen y pueden modificar la copia. Instala
las dependencias necesarias dentro del laboratorio antes de correr las pruebas.

La biblioteca expone `Executor` para procesar lotes de trabajos bajo demanda
y continuos con el límite de concurrencia del scheduler. Cada invocación de
la CLI tiene su propio scheduler. Los trabajos por SHA se rechazan hasta
que exista una copia aislada del commit.

### Observar cambios

Para ejecutar un comando al guardar cambios, usa `watch` con un programa
que termine después de cada análisis. Por ejemplo:

```sh
cargo run -- watch /ruta/al/proyecto -- node --test
```

`watch` inicia o reutiliza el laboratorio, sincroniza el proyecto y ejecuta
el primer análisis de inmediato. Después agrupa las notificaciones del
sistema de archivos hasta que pasan 250 ms sin cambios. Vuelve a leer el
inventario del host con las mismas exclusiones de `sync`. Solo sincroniza y
ejecuta el comando si cambian rutas, contenido o permisos de ejecución.

Si editas durante un análisis, el siguiente usa el estado más reciente al
terminar el anterior. La sincronización automática espera a que se libere
el volumen. Un código de salida distinto de cero no detiene la observación.
Cada ejecución aparece en `results` como `continuous`, con una generación
que empieza en 1 en cada sesión. Ctrl+C deja terminar el trabajo activo y
cierra la observación. El laboratorio queda disponible para `run` o `stop`.

### Consultar resultados

Tanto `run` como `watch` guardan cada resultado en SQLite al finalizar. Puedes consultar el
historial local en JSON aunque Docker esté apagado. El primer comando devuelve
los últimos 20 trabajos, del más reciente al más antiguo. El segundo incluye
la salida del trabajo indicado. Sustituye `3` por el ID que quieras consultar.

```sh
cargo run -- results /ruta/al/proyecto
cargo run -- results /ruta/al/proyecto --id 3
```

Cada resumen incluye programa, origen, generación si corresponde, ejecución en
segundo plano, fecha UTC de finalización, duración y código de salida. Si el
ejecutor falla, `exit_code` es `null` y `error` contiene el motivo. En la
biblioteca, activa la persistencia con `Executor::new(...).with_history()?`.
Cada trabajo se guarda en cuanto termina, aunque haya otros en curso.

El historial conserva los primeros 64 KiB de stdout y de stderr por separado.
Si se supera alguno de los límites, `truncated` vale `true`. La CLI sigue
transmitiendo la salida completa. El detalle devuelve texto UTF-8 o un objeto
con un arreglo `bytes` si la salida es binaria.

La base de cada proyecto se identifica por su ruta canónica y se guarda en
`$XDG_STATE_HOME/sqa-container/` o, por defecto, en
`~/.local/state/sqa-container/`. Los argumentos del comando se omiten.
La salida y los errores pueden contener secretos y se conservan sin cifrado
ni caducidad automática.

### Compatibilidad de Node

SQA admite `^20.19.0 || >=22.12.0`. Esto incluye Node 20 desde 20.19.0,
Node 22 desde 22.12.0 y versiones estables posteriores. Node 21 queda fuera.
SQA busca la versión de Node en este orden:

1. `.nvmrc`
2. `.node-version`
3. `engines.node` de `package.json`

Sin una declaración usa la base `node:lts-bookworm-slim`. `lts/iron`, `lts/jod`,
`lts/krypton` y `lts/lithium` eligen Node 20, 22, 24 y 26. Las versiones numéricas
conservan su precisión. Para rangos, SQA elige la menor versión mayor
compatible con el proyecto y con SQA. Luego valida la versión real de la
imagen contra ambos requisitos. Si la etiqueta no sirve, fija una versión
compatible en `.nvmrc`. SQA no recorre todas las etiquetas del registro.

Si cambia la imagen requerida, por ejemplo al cambiar la versión de Node o
actualizar SQA, `start` borra el contenedor y crea otro sin pedir confirmación.
Conserva el volumen del proyecto, pero se pierde todo lo que hubiera fuera de
`/workspace`. Si necesitas algo de ahí, cópialo antes. `check`, `watch` y las teclas
`s`, `c` y `t` del panel hacen lo mismo, porque también inician el laboratorio.
`sync` y `run` no recrean el contenedor: si está activo, fallan e indican que
requiere recreación. Ejecuta `start` para recrearlo.

## Estructura del workspace

| Paquete | Ubicación | Responsabilidad |
| --- | --- | --- |
| `sqa-container` | `src/` | CLI, Executor, historial SQLite y API pública de la biblioteca. |
| `sqa-core` | `crates/sqa-core/` | Trabajos, prioridades, cola y límites de concurrencia. |
| `sqa-docker` | `crates/sqa-docker/` | Contenedor, imagen de Node, sincronización y ejecución de procesos. |

La raíz conserva los imports `sqa_container::Scheduler` y
`sqa_container::docker::DockerManager`. Los tres paquetes comparten `Cargo.lock`.

## Arquitectura prevista

El orquestador en Rust correrá en el host. Observará los cambios del proyecto,
coordinará los análisis y permitirá al agente consultar los hallazgos a medida
que estén disponibles.

Cada proyecto tendrá un único contenedor Docker persistente. Todos sus
analizadores compartirán ese contenedor entre ejecuciones para reutilizar
dependencias y cachés sin arrancar un contenedor por cada cambio.

El runtime OCI predeterminado de SQA será `youki`. El orquestador lo solicitará
al crear cada laboratorio (equivalente a `docker run --runtime youki`) sin
cambiar el runtime predeterminado de Docker para otros contenedores.
[Youki](https://youki-dev.github.io/youki/user/basic_usage.html) debe estar
registrado en el daemon de Docker. En macOS con Colima, esto se configura
dentro de la máquina virtual Linux.

Rust envía el inventario por Bollard a un proceso de Node dentro del
contenedor. El proceso solicita los archivos que necesita, los prepara en
un directorio temporal y mantiene el registro en `/workspace/.sqa-live.json`.

## Instalar youki en Colima (ARM64)

Desde macOS, entra en la VM con `colima ssh`. Para una instalación nueva,
ejecuta dentro de la VM estos comandos con el [binario oficial de youki 0.8.0](https://github.com/youki-dev/youki/releases/tag/v0.8.0).

```sh
(
  set -eu
  test "$(uname -m)" = aarch64
  test ! -e /usr/local/bin/youki
  cd "$(mktemp -d)"
  curl -fLsS https://github.com/youki-dev/youki/releases/download/v0.8.0/youki-0.8.0-aarch64-musl.tar.gz -o youki.tar.gz
  echo "b662e71d342e2e9d6e4ce385d15bc068743b39d112deb9c248fdbf6b91e13ee9  youki.tar.gz" | sha256sum -c -
  tar xzf youki.tar.gz youki
  sudo install -m 0755 youki /usr/local/bin/youki
  /usr/local/bin/youki --version
)
```

Vuelve a macOS con `exit`. En `~/.colima/default/colima.yaml`, sustituye
`docker: {}` por el bloque siguiente. Si ya hay opciones de Docker, conserva
las existentes y añade la entrada de youki.

```yaml
docker:
  runtimes:
    youki:
      path: /usr/local/bin/youki
```

En una instalación nueva, aplica el perfil con `colima restart` cuando puedas
interrumpir los contenedores activos. Para comprobar el runtime una vez registrado,
ejecuta en macOS `docker run --rm --runtime youki node:22-bookworm-slim node --version`.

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
ordena trabajos pendientes. Al reiniciar el proceso se pierden.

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

Las pruebas de integración requieren Docker y youki. Cada una crea un laboratorio
temporal de Node 22 y limpia el contenedor y su volumen al terminar.

```sh
cargo build && sh tests/workspace-sync.sh
sh tests/watch.sh
cargo test --test executor -- --ignored
```

Usamos `rstest` para parametrizar las pruebas de la cola. Cargo lo descarga
como dependencia de desarrollo. Para ejecutar las pruebas con Nextest en macOS:

```sh
brew install cargo-nextest
cargo nextest run
```

Desde la raíz, `cargo nextest run` y `cargo test` ejecutan las pruebas de todo
el workspace. Usa `cargo test -p sqa-core` para probar la planificación sin
compilar Docker o `cargo test -p sqa-docker` para probar la integración con Docker.

## Validación de commits

Desde la raíz de cada clon, instala el validador y activa el hook local de Git.

```sh
cargo install --version 1.0.3 conventional-commits-check --root "$(git rev-parse --git-common-dir)/commit-check"
git config --local core.hooksPath .githooks
```

Usa `type(scope): descripción`, por ejemplo `feat(watcher): detect file changes`.
El scope es obligatorio. La descripción debe empezar en minúscula, tener como máximo
72 caracteres y terminar sin punto. También se admite `feat(api)!: change response format`.
