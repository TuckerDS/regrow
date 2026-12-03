# ReGrow

**Recuperación completa de discos y datos, multiplataforma, desde el propio
sistema operativo.**

*Autor: IA local driven by TuckerDS · Copyright © 2026 TuckerDS · Licencia
GPL-3.0-or-later.*

### In English (summary)

ReGrow is a free, multi-platform tool for recovering disks and the data on
them, running from the host operating system — no boot floppy, no bootloader.
It reads raw sectors, tells healthy sectors apart from slow and unreadable
ones, forces the drive to remap the bad ones (backing their content up first),
images a failing disk to a fault-tolerant file with resumable progress, and
stress-tests the write path of every sector it touches. Written in Rust: the
engine and the field build (`--no-default-features`) use only the standard
library — zero dependencies, one binary, for macOS, Linux and Windows; the
optional live interface adds a single direct dependency (crossterm).

---

## La idea

ReGrow quiere ser una sola herramienta libre que cubra el ciclo entero de
recuperación de un disco con sectores dañados:

1. **Diagnosticar** — leer los sectores crudos y separar los sanos de los lentos
   y los ilegibles, con medida real de latencia (bandas T1–T4) y battery
   multi-patrón de la ruta de escritura.
2. **Recuperar el medio** — provocar la reasignación (`remap`) de los sectores
   problemáticos para que el disco los abandone, respaldando antes su contenido.
3. **Extraer los datos** — volcar el disco a una imagen tolerante a fallos,
   reintentando las zonas malas y reanudando donde se quedó, con mapa de
   progreso compatible con los mapfiles de texto de GNU ddrescue.
4. **Recuperar los datos** — firmas de sistemas de archivos y particiones, y
   *file carving* de último recurso en `recover` (con dueños y nombres del
   propio objeto; el tallado pesado sigue delegado a PhotoRec).

Está **inspirado en las utilidades clásicas de regeneración de sectores (HDD
Regenerator, DRevitalize, Victoria, badblocks)** y en las herramientas libres de
rescate (ddrescue, TestDisk/PhotoRec), con el objetivo de **unificar esas
escuelas en un solo programa** en lugar de repartir el trabajo entre cuatro
utilidades distintas.

## Principios

- **No empeorar el disco.** Todo modo destructivo es explícito: por defecto los
  sectores ilegibles **no** se reescriben, y cada sector problemático puede
  respaldarse antes de tocarlo. Lo ya recuperado es intocable: un rescate solo
  puede mejorar, nunca repetir ni borrar.
- **Sin disquete de arranque ni bootloader.** Trabaja desde macOS, Linux o
  Windows sobre el dispositivo crudo (`/dev/rdiskN`, `/dev/sdX`,
  `\\.\PhysicalDriveN`) o sobre una imagen de archivo.
- **Motor sin dependencias.** El motor y el build de campo (`--no-default-features`)
  usan solo la biblioteca estándar (sin *crates*): ni OpenSSL, ni libclang, ni
  Python. La interfaz viva opcional añade una única dependencia directa
  (crossterm). Se compila para las tres plataformas desde un único código.
- **Progreso que no se pierde.** Cada pasada deja un registro y un punto de
  reanudación (checkpoint y mapfile reescritos al menos cada 60 s, aun con el
  medio extremadamente lento); Ctrl+C y `kill` abortan por sector, sin perder
  lo avanzado.

## Estado actual

Versión **0.7.0** — en uso sobre operaciones de recuperación reales. En `main`
avanza la interfaz viva bilingüe (la 0.8.0).

| Ya disponible | En camino |
|---|---|
| `scan` / `repair` / `refresh` / `regenerate` / `prescan` / `speedtest` / `smart` / `selftest` | paneles de islotes y lanzamiento en la interfaz viva (0.8.0) |
| `rescue`: disco→imagen por fases (bloques directos, división binaria, rascado sector a sector, pasada inversa) con sidecar de respaldo previo | |
| Control de ritmo y reanudación del rescate: `--rate-limit`, `--min-read-rate`, `--max-error-rate`, `--requeue`, `--preview`, `--log-rates` | firmas de tallado ampliadas y más fabricantes en la escalera de nombres |
| `rescue --generate-map` (herencias de `dd`: el mapa se deduce de la imagen) y `--skip-adaptive` (salto adaptativo tras bloques fallidos) | |
| `maps`: operaciones entre mapfiles sin tocar discos — fusionar (`merge --mode or/and/xor`), contrastar (`diff`), resumen con áreas de daño (`status`), test de rescate completo (`done`), transformar (`invert`/`complete`/`retype`/`shift`), anotar como texto comentado e importable (`annotate`), evidencia forense DFXML (`dfxml`), importar/exportar listas badblocks, bitmaps y mapfiles de texto | |
| `fs`: capa lógica de solo lectura — `status` (firmas y tablas MBR/GPT con CRC, geometría NTFS/FAT32 y estado de cada estructura según el mapa), `ls` (listado desde la `$MFT` sin montar, borrados marcados), `report` (JSONL de los metadatos que mueren en cada tramo pendiente); opción `f` en el menú | restauración de estructuras (GPT desde backup, sectores de arranque) |
| `recover`: reconstrucción forense guiada por metadatos (NTFS/FAT32) sobre imagen+mapfile — escribe solo bajo `--out`, preserva tamaños, declara huecos, borrados sin renombrar, tallado por firmas de último recurso con dueños y nombres del propio objeto, manifiesto JSONL + DFXML con IDs estables; opción `r` en el menú | |
| `clone --from PATH --raw N \| --dev PATH`: clonado sector a sector con las fases y el mapfile reanudable del rescate | |
| `sanitize <modo>`: saneado completo del medio, delegado a las herramientas del sistema y con doble confirmación | |
| Verificación directa del firmware (`--verify`, `--timeout`): comprueba bloques sin transferir su contenido; donde el medio no la expone, degrada a lecturas normales y lo dice | |
| Forense ATA de solo lectura (modelo, firmware, máximo nativo, HPA/DCO/AAM/APM) en `smart` y en las cabeceras de las pasadas | |
| `speedtest --seek`: perfil de tiempos de posicionamiento (media/mediana/p95) con las RPM del medio desde SMART | |
| Mapfile binario propio (atómico, con CRC32) + importación/exportación de mapfiles de texto compatibles con ddrescue | |
| Pasada quirúrgica `--import-map` en `scan/repair/refresh/regenerate/testwrite`: solo los tramos pendientes, sin releer ni reescribir lo bueno | |
| `testwrite`: battery multi-patrón (00/AA/55/FF + restauración verificada) con flags `W` (escritura mala) y `M` (marginal) | |
| `surfmap`: mapa de superficie HTML (calor sector a sector, zoom, y dibujado desde un mapfile) | |
| Menú interactivo con panel en vivo; **`regrow` a secas abre el menú** | |
| Detección de dañados y **latencia clasificada por bandas T1–T4** (`--latency 5,20,50,200`) | |
| Reanudación automática (`DISKn.state`, `--resume`) y Ctrl+C/`kill` limpios por sector | |
| Registros `DISKn.LOG` + `disklist.cfg` con rotación `.001–.005` | |
| Soporte de discos 4Kn (bloques de 4096 B) y 512e/512n | |
| HDD vs SSD/NVMe: regenerar y battery sobre páginas sanas de un sólido consume ciclos de vida, bloqueado salvo `--ssd-wear-ok`; `testwrite` nunca corre sobre un dispositivo montado | |
| **Barrido bulk por defecto en `scan`**: lecturas por bloques de 1024 sectores (512 KiB) con hebra de prefetch anticipada; `--bulk 128`, `256`, `512` o `1024`, `--no-prescan` y `--no-prefetch` devuelven el ciclo clásico sector a sector | |
| `--jobs N`: escaneo continuo en paralelo (techo 4 hebras) **solo** en medio sólido confirmado; en mecánico o sin confirmar se rechaza, y fuera del escaneo continuo la pasada es mono-hilo con aviso | |
| Cola `DISKn.journal`: los records cerrados se vuelcan cada 1024 con descarga forzosa, sobreviven a un corte duro o un apagón, y la siguiente pasada los absorbe con aviso | |
| `regenerate` escribe en bloques de 256 sectores (128 KiB) con la verificación intacta sector a sector; `--sync sector` conserva la presión por sector físico | |

## Uso rápido

```bash
# Arranque pelado: abre el menú interactivo (pregunta unidad, modo y rango)
regrow

# Escanear sin reparar, de principio a fin, escribiendo registros
sudo regrow scan --raw 2

# Reparar solo los dañados, respaldando antes de reescribir
sudo regrow repair --raw 2 --backup /tmp/respaldo

# Rescatar el disco a una imagen tolerante a fallos (reanudable; el mapa
# entiende los mapfiles de texto de ddrescue)
sudo regrow rescue imagen.raw --raw 2 --export-map imagen.map.log

# Informe forense por fichero a partir de la imagen y su mapa (solo lectura):
# qué metadatos mueren en cada tramo pendiente y cuánto daño tiene cada uno
regrow fs report imagen.raw --map imagen.map.log --runs

# Reconstrucción forense guiada por metadatos NTFS o FAT32: escribe solo
# bajo --out, preserva tamaños, declara los huecos y deja manifiesto JSONL + DFXML.
# Como último recurso talla además las zonas sin dueño y los tramos pendientes
# del mapa, adjudicándolos a su dueño o al nombre que sus bytes declaran
regrow recover imagen.raw --map imagen.map.log --out recuperado

# Ajustar el tallado de último recurso: regiones extra, firmas propias, hilos
regrow recover imagen.raw --map imagen.map.log --out recuperado \
  --where 15400000-15900000 --sigs firmas.txt --jobs 4

# Pasada quirúrgica: solo los tramos que un mapa ajeno dejó pendientes
sudo regrow testwrite --raw 2 --import-map imagen.map.log --backup /tmp/respaldo

# Battery de escritura sobre un rango (protege con sidecar y restaura)
sudo regrow testwrite --raw 2 --start 0 --end 4096 --backup /tmp/respaldo

# Mapa de superficie HTML a partir de los registros de la pasada
regrow surfmap --id 2 --out mapa.html

# Ajustar los umbrales de las bandas de latencia en ms (o 'off')
sudo regrow scan --raw 2 --latency 5,20,50,200

# Reanudar la pasada interrumpida
sudo regrow scan --raw 2 --resume
```

El menú ofrece reanudar sola una pasada interrumpida cuando la unidad tiene un
checkpoint pendiente: no hace falta saber en qué sector se cortó. Para ayuda
completa: `regrow --help`.

## Compilar y binarios

```bash
cargo build --release                           # nativo, con interfaz viva (crossterm)
cargo build --release --no-default-features     # build de campo: cero dependencias
scripts/dist.sh                                 # seis binarios publicables en build/dist/:
                                                #   regrow-macos, regrow-linux (estático),
                                                #   regrow-windows-x64.exe — y sus gemelos -std
```

`scripts/dist.sh` usa mingw-w64 (Windows) y un enlazador musl (Linux estático,
para que el binario no quede atado a la glibc de la máquina de build); quien no
los tenga simplemente no genera ese binario. Requiere Rust 2021. El build de
campo no tiene *crates*: el acceso de bajo nivel se hace con llamadas directas
a la libc y a la API de Windows; los nombres sin sufijo `-std` añaden la
interfaz viva con su única dependencia directa (crossterm). La suite se prueba
en CI sobre las dos variantes y los tres sistemas.

La suite normal no toca discos ni mueve grandes volúmenes. El guardián del
rendimiento del barrido sí: crea un banco sintético de 800 MiB y mide las tres
rutas del escaneo. Se invoca a propósito, y se le puede señalar un banco ya
creado con `REGROW_BENCH_BANK`:

```bash
cargo test -- --ignored banco_sintetico       # barrido bulk vs sector a sector vs paralelo
REGROW_BENCH_BANK=/ruta/banco.raw cargo test -- --ignored banco_sintetico
```

## Rendimiento medido

Banco sintético de 800 MiB (1 638 400 sectores) sobre un NVMe interno, builds release,
el mismo harness para las dos versiones (cada corrida re-crea el banco; se reporta el
mejor tiempo de 2–5 corridas). Comparado con 0.6.0:

| ruta | 0.6.0 | ahora | |
|---|---|---|---|
| `scan` — lo que cada versión hace por defecto | 2,90 s | **0,20 s** | **14×** |
| `scan` en su ruta bulk (`--prescan` de 128 sectores vs bloques de 1024 + prefetch) | 0,23 s | 0,20 s | 1,1× |
| `scan --no-prescan` — la ruta que cronometra sector a sector | 2,90 s | 2,86 s | sin regresión |
| `regenerate` a durabilidad igualada (`--sync off`) | 21,6 s | 15,5 s | 1,4× |
| `regenerate` con la durabilidad que cada versión declara (`every`: 1 descarga por sector → 1 por bloque de 256 sectores; sobre 16 MiB) | 699,8 s | **3,1 s** | **226×** |
| `regenerate --sync sector` — presión máxima, ambos sector a sector (16 MiB) | 693,6 s | 705,3 s | paridad |

Lectura honesta de esas cifras: la mayor parte del salto de `regenerate` viene de
descargar por bloque en lugar de por sector, que es justo lo que promete escribir en
bloque. La escritura en bloques de 128 KiB con la verificación sector a sector intacta
vale 1,3–1,4× a durabilidad igualada, y `--sync sector` sigue costando lo de antes
porque conserva su semántica de sector físico. Las lecturas por sector de la fase de
regeneración son las que producen las medidas de retardo y las banderas T/U/V/X, así
que no se anticipan: ese es el techo honesto de este modo. El barrido bulk, en cambio,
gana por recuento de llamadas: 1.600 lecturas de 512 KiB frente a 12.800 de 64 KiB o
1.638.400 de 512 B sobre el mismo rango.

## Registros

ReGrow escribe su propia cadena de registros interoperable con el formato
histórico de este tipo de herramientas: `diskstats/DISK<n>.LOG` con líneas
`sector=FLAG<repeticiones>` (S inicio, L cierre, B dañado, R recuperado,
T/U/V/X para las bandas de latencia T1–T4, W escritura mala y M marginal) y
`disklist.cfg` con las unidades vistas. La rotación conserva las últimas cinco
pasadas como `.001` … `.005`.

## Advertencia

Manipular sectores crudos puede **destruir datos**. Prueba primero con un disco
del que no necesites nada, y haz una copia de seguridad antes de usar `repair`,
`regenerate`, `testwrite` o `--allow-data-loss`. Ningún programa recupera un
disco cuyo cabezal o electrónica ha fallado físicamente.

## Licencia

GPL-3.0-or-later, © 2026 TuckerDS. ReGrow es software libre: puedes usarlo,
estudiarlo, modificarlo y redistribuirlo bajo los mismos términos. No tiene
garantía de idoneidad.
