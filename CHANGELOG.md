# Change Log

Todos los cambios notables de ReGrow se documentan en este archivo.
El formato sigue [Keep a Changelog](https://keepachangelog.com/es/1.1.0/)
y el versionado sigue [Semantic Versioning](https://semver.org/lang/es/).

## [Unreleased]

## [0.9.0-alpha.4] - 2026-12-07

### Arreglado

- `fix bootsector` sobre una imagen que es copia de una partición (sin tabla
  de particiones propia): ya no falla al localizar la geometría. Las entradas
  de tabla que declaran sectores fuera del medio se descartan como geometría
  —en una imagen así las cuatro «entradas» no son tabla sino el bootstrap del
  propio arranque—; cuando ninguna tabla es legible pero una copia de arranque
  parsea en su colocación canónica (sector 0, último sector del volumen, +6
  en FAT32), el medio se lee como un único volumen con la interpretación
  declarada, y su partición 1 es el dominio completo. El par NTFS busca además
  su contraparte en el último sector del dominio cuando ni el primario ni el
  +6 parsean. Sobre discos con tabla legible ningún comportamiento cambia.

## [0.9.0-alpha.3] - 2026-12-07

### Fixed

- Windows: una corrida sobre un nodo crudo sintetizado como archivo regular
  (`--dev <archivo>`, los loops de prueba) ya no refusaba al abrir: la
  sonda de longitud del dispositivo rechazaba el handle del archivo, y ahora
  la longitud se lee del sistema de archivos cuando la ruta es un archivo
  regular con tamaño. Un handle de dispositivo o directorio que no responda
  a la sonda sigue refusando honesto. En Unix y macOS nada cambia.

## [0.9.0-alpha.2] - 2026-12-07

### Añadido

- `regrow fix gpt` y `regrow fix bootsector`: reparación de estructuras de
  arranque desde su contraparte sana. GPT: cabecera y array de entradas,
  primaria o backup, dictaminadas cada copia por su propio CRC32; arranque:
  el sector 0 de NTFS con la copia en el último sector del volumen, y el de
  FAT32 con su respaldo declarado (+6). regrow copia bytes verificados y
  jamás los inventa: si ninguna copia es contraparte dictaminada, refus con
  el diagnóstico de cada una. La reparación es bidireccional (sano→podrido en
  ambos sentidos) y cada sector proyectado se muestra antes de escribir.
- Disciplina de la corrida: respaldo propio antes de cada escritura
  (`<dominio>.fix-respaldo`, o `DIR/DISK0.bak.raw` con `--backup`), corrida
  declarada sector a sector en un manifiesto JSONL junto al dominio
  (`<dominio>.fix-manifiesto`) con el antes/después de cada sector, su origen
  y su hora, relectura y re-dictamen al cerrar — si la reparación quedó
  incompleta se declara y se imprime el comando de retroceso — y palabra
  REPARAR/REPAIR tecleada para ejecutar (`--yes` la reemplaza; `--dry-run`
  proyecta sin escribir nada). El retroceso `--restore-from <manifiesto>`
  rearma la corrida desde sus propios registros y devuelve los sectores a su
  estado anterior, respaldando lo que reemplaza en un sidecar propio
  (`<dominio>.fix-retroceso-respaldo`): las dos cadenas de auditoría quedan
  verificables. Ninguna escritura cae fuera del dominio pedido, y el mapa del
  rescate jamás se modifica: su estado solo anota la vista previa.
- Puerta de caché de escritura en medios físicos: en ATA gobernable, SET
  FEATURES (pass-through SG_IO) apaga la caché antes de escribir y el cierre
  del medio descarga la caché del disco; NVMe, puentes USB y nodos sin
  pass-through se declaran degradados — vaciados y revalidación compensan y
  la corrida no se detiene por la declaración, que queda también en el
  manifiesto. Si regrow apagó la caché, el cierre avisa de que la deja
  apagada: no la re-activa a espaldas del operario.
- Menú EXPERT: grupo «Estructuras de arranque» (tecla 8) con Reparar GPT y
  Reparar sector de arranque. El panel de lanzamiento declara desde dónde se
  copia, qué respaldo y qué manifiesto quedan, el alcance del MBR protector
  (`m`) y la partición (`1..9`); `d` alterna ensayo (proyectar sin escribir)
  y corrida aplicada, que pide la palabra en el propio panel.

### Notes

- Los sectores reparados quedan anotados solo en el manifiesto de la
  reparación: el mapfile del rescate se abre de solo lectura siempre.
- La puerta de caché se aplica al cerrar la corrida; el aviso de caché
  apagada sale también cuando la corrida se interrumpe: lo hecho al medio se
  dice siempre.
- Escalón alfa de la capa de escritura: la gradación alfa→beta→final la
  marca el trabajo de campo.

## [0.9.0-alpha.1] - 2026-12-06

### Added

- `CONTRIBUTING.md`: la convención de lengua del código, el auditor
  idiomático (`scripts/idiom_audit.py` con su allowlist justificada) y los
  gates completos, por escrito en el repo.
- CI: job `docs` (ambas variantes) que trata los enlaces intra-doc rotos
  como error, y corre los doc-tests junto al libro de docs.

### Changed

- Superficie de la librería reducida a lo que regrow expone de verdad: el
  binario, los módulos del menú (`menucore`) y el formato de mapfile
  (`mapfile`) siguen documentados en inglés y sellados por
  `#![warn(missing_docs)]` a nivel de crate; los módulos internos del motor
  dejan de formar parte del libro de API.
- Todo el código declarado en español pasa a inglés (renames puros, sin
  cambio de comportamiento): la capa de interfaz viva (`vigia`→`watch`),
  el panel de ejecución, la máquina de estados del menú, el registro forense
  de objetos y el módulo del catálogo bilingüe (`textos`→`catalog`). Los
  formatos observados —`DISKn.LOG`, mapfiles, manifiestos, salida de la CLI—
  quedan byte a byte idénticos.
- La documentación `///` de la superficie pública y las cabeceras de sus
  módulos están en inglés; los tests conservan sus nombres en español como
  requisitos legibles.

### Notes

- Escalón alfa de la nomenclatura: los formatos y la CLI no cambian; la
  gradación alfa→beta→final la marca el trabajo de campo.

## [0.8.2] - 2026-12-05

### Fixed

- Importar un mapfile de ddrescue ya no pasa en silencio sobre su leyenda:
  en ddrescue 1.29 `/` significa «aún sin rascar 1:1» (zonas que su
  estrategia de saltos dejó sin intentar sector a sector), no «probado y
  agotado». ReGrow los mantiene agotados por seguridad (jamás escribe sobre
  ellos a ciegas), pero ahora avisa cuántos son y sugiere `--requeue` para
  darles su primera pasada fina cuando la pasada no la trae ya.
- La cabecera del surfmap usa GiB, la misma unidad binaria que `maps status`
  y las anotaciones: un mismo disco ya no parece de dos tamaños distintos
  según el visor que se consulte.
- El menú ya no responde «opción inválida» al pulsar ESC en la pantalla de
  inicio: en la raíz no hay a dónde volver, así que ESC sale limpio, igual
  que `q` o `0`.
- Los prompts del menú que prometen «esc» aceptan ahora la tecla ESC física
  (que un terminal entrega como byte suelto): antes podía tomarse por un
  valor y fabricar rutas fantasma, y había que escribir la palabra a mano.
- El artefacto de la ventana derivada de islotes sigue el idioma de la
  interfaz: con la UI inglesa se llamaba `<mapa>.ventana.map`; ahora es
  `<mapa>.window.map`.
- Durante una pasada en pausa el reloj del panel se congela: `elapsed` y la
  ETA dejan de contar mientras el motor está parado. El tiempo en pausa no
  es tiempo trabajando sobre el disco.
- «Cambiar rango (conserva el checkpoint)» durante la pausa ahora pregunta el
  rango nuevo de verdad: dejar la respuesta vacía retoma exactamente donde
  quedó la pasada, y teclear un número lo cambia. Antes el menú volvía al
  lanzamiento con el rango viejo sin preguntar nada.
- En `fs status`, una entrada MBR cuyo rango no cabe en el dominio se marca
  «fuera del disco» en vez de presentarse como una fila más; cuando ninguna
  entrada cabe, el informe lo declara explícitamente: eso se lee como basura
  residual del sector 0, no como una tabla de particiones.
- La lista de islotes pendientes explica su propio conteo bajo el título:
  los islotes fusionan tramos malos contiguos y huecos sin mapear, y por eso
  el mismo mapa da un número distinto que las áreas de `maps status`, que
  las mantiene separadas a propósito.
- Las entradas MAPAS y MEDIO del menú dejan de anunciarse «llega con la
  interfaz viva»: también se recorren en el menú plano.
- Los subpaneles de valor libre del ajuste de la pasada ya no imprimen dos
  veces su pregunta de ayuda: la estrena el propio editor de texto.

## [0.8.1] - 2026-12-04

### Fixed

- Windows: escribir el sello `Created=` del log de registros ya no puede
  abortar el programa. El sello local se calcula ahora con
  `GetTimeZoneInformation` y la variante propia del formato `asctime`; el
  CRT de Windows (`_localtime64` + `asctime`) quedó retirado: validaba el
  `struct tm` con reglas propias y abortaba el proceso entero con fast-fail
  `0xc0000409`, demostrado en los runners de CI al escribir el footer. Los
  binarios de Windows de 0.8.0 estaban afectados por este defecto.
- Windows: cerrar una pasada que no escribió nada ya no aborta con
  `Access is denied`. El flush final solo se pide cuando hay escrituras
  pendientes (`FileImage` y `RawDisk` lo registran); antes el cierre exigía
  fsync también sobre destinos abiertos en solo lectura, algo que Unix
  tolera y Windows rechaza.
- Windows: el guard de terminal ya no se declara activo sin terminal. El
  raw mode exige un fd de terminal real (`_isatty`); sin él `TermGuard`
  queda inactivo y no se escriben secuencias de pantalla alternativa sobre
  una salida redirigida (crossterm declaraba el modo activo incluso con
  stdin a un pipe).

## [0.8.0] - 2026-12-04

### Added

- **Interfaz viva opcional** (feature `ui`, única dependencia directa del
  binario: crossterm): arranque pelado o `regrow menu` abre un menú en
  pantalla alternativa con teclado y ratón (click equivale a tecla), panel de
  progreso en vivo con el motor corriendo en su hilo, superposición de pausa
  con las cinco opciones del mockup clásico, y panel de cierre que ofrece
  reanudar. Menús simple y experto con grupos: pasadas, rescate/copia,
  forense, mapas y medio.
- **Panel AJUSTE honesto**: la pasada muestra cada opción con su valor real y
  su puerta con motivo (bulk, prefetch, jobs, durabilidad, verificación,
  bloque/reintentos, ventana), y no puede ofrecer lo que la CLI rechazaría:
  los quince rechazos de edición son idénticos a los del CLI.
- **Edición de AJUSTE con menú de opciones**: pulsar un campo solo (número o
  nombre) abre su pantalla intermedia, donde los valores cerrados se eligen
  por tecla o clic (click≡tecla) con el actual resaltado; los campos de valor
  libre (bloque/reintentos y ventana) se editan inline con la gramática de la
  CLI. La edición rápida de una línea («1 256», «bulk 256») sigue valiendo.
- **ISLOTES pendientes**: lista de zonas malas ordenada por tamaño (rango,
  sectores, MiB y situación honesta desde el propio mapfile), marcado por
  número y ventana derivada que actúa sin editar jamás el mapa maestro.
- **Guardián de terminal**: el modo crudo y la pantalla alternativa vuelven
  SIEMPRE a un estado utilizable en cualquier salida, incluido un fallo
  abrupto (la restauración ocurre antes de imprimir el error). Sin terminal
  real, sin `TERM` o con terminal menor de 80×24 la interfaz degrada con
  aviso al menú de texto, con el mismo motor y las mismas garantías.
- **Interfaz bilingüe completa, inglés por defecto**: todos los mensajes de
  motor, menús y paneles viajan por un catálogo interno; el idioma lo elige
  el sistema (`LANG`/`LC_ALL`) y `--lang es|en` manda sobre él. Los artefactos
  no cambian de idioma: mapfiles, `DISKn.LOG`, `disklist.cfg` y exports son
  byte a byte idénticos en ambos (con la única excepción de la estampa
  horaria `Created=` del log).
- **Panel de estadísticas del mapa de unidades**: sectores inspeccionados,
  dañados persistentes, recuperados y lentos por banda, span de la pasada,
  listas de cada clase y borrado de estadísticas/checkpoints con confirmación.
- `scripts/dist.sh` publica las dos variantes por sistema: los binarios de
  siempre (con interfaz viva) y sus gemelos «-std»
  (`--no-default-features`): el build de campo puro de la biblioteca
  estándar, cero *crates*.
- CI (GitHub Actions) prueba las dos variantes sobre Linux, macOS y Windows.
- Pruebas de proceso: golden bilingüe byte a byte (tres caminos del idioma)
  y smokes contra pseudo-terminales reales (panic en pantalla viva,
  degradado 40×10, ESC en plena pasada con checkpoint en disco).

### Changed

- El menú interactivo de texto pasa a ser el mismo estado máquina que la
  pantalla viva: una sola máquina de teclas, dos renderers, misma gramática
  de salida del motor (logs, mapfiles y checkpoints intactos).
- El README detalla el build de campo sin dependencias; el wording público de
  «cero dependencias» se acota con exactitud: motor y build de campo sí; la
  interfaz viva añade una única dependencia directa.

### Fixed

- ISLOTES dice qué filas hay cuando el número tecleado no existe («no islet
  4000: the list has rows 1..972») y su lista no se mueve por un número falso;
  el aviso viaja dentro de la propia pantalla, que se repinta en cada tecleo.
  Además `q` cierra el menú desde ISLOTES y desde el anuncio de la ventana a la
  primera pulsación, como promete la barra del objetivo («[o]bjective [q]uit»):
  antes esas pantallas descartaban la salida, repintaban y volvían a pedir otra
  tecla.
- Los visores de MAPAS e ISLOTES heredan el mapfile que la pasada dejó junto al
  objetivo (`<imagen>.map` del rescate y del relleno, `<imagen>.clone.map` de
  la copia): el menú lo nombra en pantalla y deja de pedir `--map` a quien
  acaba de hacer la pasada. Solo se hereda un mapa que EXISTE — jamás se
  inventa — y un disco crudo, que no tiene convención de nombre, sigue con su
  aviso honesto. Cuando la pasada cerró sin pendientes, ISLOTES dice «no damage
  recorded» en lugar de pedir un mapfile que nadie necesita.
- La lista de ISLOTES de la interfaz viva alcanza toda la lista: el número se
  escribe multi-dígito (35, 147) con Enter para confirmar y ESC para abandonar
  sin confirmar, y cuando la lista no cabe entera se recorre con `[n]` y `[p]`
  con una línea honesta que dice qué filas muestra y de cuántas («rows
  141-160 of 941 · page 8/48»). Marcar un islote de otra página lleva la lista
  a esa página para que la marca quede a la vista. Antes la tecla era un dígito
  suelto (1..9) y el resto de la lista quedaba inalcanzable; un número de tres
  cifras ni siquiera se entendía en el menú de texto. El click sobre una fila
  sigue equivaliendo a su tecla, también en las páginas siguientes.
- Una cancelación en el lanzamiento vivo ya no es muda: si el gate de
  durabilidad rechaza la respuesta (solo «y» exacta continúa, paridad con la
  CLI) se lee una nota breve que dice qué se esperaba, pintada dentro de la
  siguiente pantalla — la repintada del menú vivo borraba cualquier impresión
  suelta. Una tecla sin papel en pantalla (un «y» suelto en el panel de
  lanzamiento, por ejemplo) recibe su aviso «invalid option» en vez de
  silencio. La declinación intencionada (ESC, Ctrl+C) sigue sin avisar.
- La interfaz viva solo pide pulsaciones de ratón (secuencias de terminal
  1000 + reporte SGR 1006): jamás arrastre (1002) ni movimiento (1003). Los
  reportes de movimiento dejan de inundar la cola de entrada — no salpican
  los prompts en vivo ni se escapan a la shell al salir, donde bash los leía
  como comandos. El click ≡ tecla sigue funcionando igual.
- La interfaz viva sobrevive a la terminal caída: si la ventana o la sesión
  SSH muere mientras el programa sigue vivo (el fd del terminal queda
  «leyente» para siempre), la interfaz ya no se queda girando sobre él ni
  quemando CPU — lo detecta por su cuenta con una espera acotada y sale
  limpio, con el checkpoint de la pasada intacto igual que con ESC o Ctrl+C.
  En plena pasada, la caída aborta por la misma puerta; en el menú, la salida
  es inmediata. La detección y el reenvío de teclas viajan por un relevo con
  pseudo-terminal propio; el fd del usuario jamás se mueve de fd 0 mientras
  dura la sesión.
- Las notas del motor y del panel durante una pasada ya no pueden entrar en
  pánico si la terminal muere a mitad (escriben tolerando el fallo: el
  registro completo vive en el log de todos modos).
- El arranque sin argumentos equivale por fin a `regrow menu`: consulta la
  capacidad de la terminal y en una terminal capable abre la interfaz viva
  (antes degradaba siempre a texto). El selector de unidad re-pregunta si la
  entrada falla, y `q`, `0` o ESC salen limpio en vez de terminar en un falso
  «error opening the unit».
- La interfaz viva deja de tragarse el movimiento del ratón: las secciones
  planas sueltan el tracking del ratón antes de salir de la pantalla
  alternativa y lo recuperan al volver a vivo (antes, con el tracking activo
  durante el selector, la terminal inyectaba reportes de ratón en los prompts
  leídos en modo canonical).
- En la interfaz viva el selector de objetivo es único: la pantalla OBJETIVO
  elige (lista de nativos o `r` + ruta), sin pregunta plana aparte; lo elegido
  queda marcado con ▶ y es el objetivo activo que muestra la barra del menú.
  La variante degradada y la de campo conservan su selector plano de siempre
  con re-pregunta.
- Las salidas breves de los visores (SMART, selftest, estadísticas, mapas,
  forense) quedan a la vista: la interfaz permanece en pantalla normal hasta
  que el operador pulsa Enter para volver al menú (antes subía de inmediato y
  tapaba lo impreso).
- Los visores ligero del menú (smart, selftest, speedtest, mapas, forense)
  conocen el objetivo elegido en el menú: al abrirse el contexto se espeja en
  las opciones de la CLI equivalente (antes respondían «el objetivo falta»
  cuando el objetivo no vino de argumentos).
- El speedtest del menú y el arranque de selftest por letra viajan ahora por
  la pantalla normal: las preguntas de sector con la gramática de la CLI y el
  resumen a la vista hasta que el operador pulsa Enter (antes el resumen
  imprimía bajo el menú y desaparecía).
- Teclas cocidas por el terminal: cuando «Esc + tecla» llegaban juntas
  mientras la interfaz redibujaba, crossterm las entregaba como una sola
  combinación sin papel de menú y la navegación se clavaba; la máquina las
  separa en las dos teclas que el operador realmente pulsó.
- Las preguntas de la sección plana (sectores, rutas, ventana) usan el mismo
  lector que la pantalla viva: ya no pueden quedarse colgadas por una tecla
  consumida antes por el otro lector.
- Los prompts de entrada dejan un hueco visible antes de lo que el operador
  escribe, en la pantalla viva y en la plana (antes la respuesta podía salir
  pegada al texto fijo: «…back without changing0 2621440»).
- El panel de cierre de la interfaz viva se lee en el idioma de la interfaz:
  el título llegaba cocido en español («CIERRE DE PASADA» bajo una interfaz
  inglesa); ahora viaja desde el catálogo, como el de cualquier pantalla.
- La interfaz viva responde al cambio de tamaño de la terminal en caliente:
  cada pantalla se redibuja de inmediato al nuevo tamaño, sin esperar otra
  tecla del operador (antes un resize con la interfaz activa dejaba restos
  del frame antiguo y no recuperaba al agrandar). Bajo el mínimo vivo
  (80×24) la vista baja limpia a texto plano, con el aviso de degradación,
  y recupera el panel vivo cuando el tamaño vuelve; el panel de progreso en
  plena pasada y los prompts en curso aplican la misma regla.

## [0.7.0] - 2026-12-02

### Added

- El **barrido bulk previo es default en `scan`**: una pasada de lecturas por
  bloques (1 syscall por cada 1024 sectores = 512 KiB) deja la lista corta de
  zonas problemáticas y solo esas se cronometran sector a sector. `--no-prescan`
  devuelve la pasada al ciclo sector a sector de siempre; `--bulk 128|256|512|1024`
  fija el tamaño del bloque. Un bloque damnificado se degrada a sub-bloques de
  128 sectores, que son los aislados uno a uno: el barrido grande no contamina
  la medida de los retardos. En `repair`/`refresh` el barrido sigue siendo
  opt-in (`--prescan`).
- **Prefetch de lectura** en el barrido bulk: una hebra anticipa el bloque
  siguiente por un lector propio mientras la pasada pinta y vigila el actual.
  El cronómetro sigue cubriendo solo la lectura real del sector medido. Con
  `--verify` (comprobación directa del firmware) la hebra queda apagada;
  `--no-prefetch` la desactiva.
- **Escaneo paralelo sobre medio sólido confirmado**: `--jobs N` (techo 4; sin
  flag el motor usa 2) reparte el `scan` continuo en hebras sobre tramos
  contiguos alineados al bloque bulk, y fusiona registros y contadores sin
  cambiar el resultado de la pasada. El checkpoint solo avanza por el prefijo
  común a todas las hebras. Degradaciones honestas: en medio mecánico o sin
  confirmar se rechaza (varias hebras solo disputarían el cabezal) y fuera del
  escaneo continuo —bisturí y los demás modos— la pasada es mono-hilo con aviso.
- **Cola de registros ante cortes duros**: cada 1024 records *cerrados* se
  vuelcan con descarga forzosa a `DISKn.journal`, de modo que un `kill -9` o un
  apagón ya no se llevan toda la medida de una pasada en curso. La siguiente
  pasada sobre la misma unidad la absorbe: la cola se lee **al abrir la pasada**,
  antes de journalizar lo propio — una pasada sana no se absorbe a sí misma ni
  cuenta veredictos propios como rescate —, los records recuperados se fusionan
  con su registro y la cola se retira solo después de escribir el `.LOG`, con
  aviso del número de records rescatados. Una cola que existe pero no se puede
  leer se CONSERVA intacta: la resistencia no depende de que la lectura salga
  bien. Solo viajan records cerrados (nunca un tramo en curso) y jamás se
  inventa un flag que el motor no midió.

### Changed

- `regenerate` acumula los sectores regenerados en un búfer alineado y los
  vuelca en bloques de 256 sectores (128 KiB); la **verificación sigue sector a
  sector** y un vuelco que falla degrada ese bloque a escritura por sector sin
  descartar lo ya verificado. Consecuencia honesta: `--sync every` descarga ahora
  por bloque, no por sector. `--sync sector` conserva la máxima presión remapeante
  (descarga tras cada sector físico) y por eso apaga la escritura bulk.
- En discos 4Kn/512e, caído un bloque físico, el motor no vuelve a pedir ese
  bloque muerto para cada sector que contiene: pasa directo al tratamiento
  sector a sector, y una relectura que tenga éxito reactiva el intento bulk.

### Fixed

- `maps export` acepta la salida con `--out <archivo>` (la forma ya
  documentada) o como segundo posicional; antes `--out F` creaba un
  fichero literal llamado `--out` e ignoraba la ruta pedida.

## [0.6.0] - 2026-12-01

### Added

- Orden nueva `recover`: reconstrucción forense guiada por metadatos
  NTFS o FAT32 sobre una imagen (`regrow recover <imagen> --map M --out DIR`,
  con `--partition`, `--max-entries`, `--manifest`, `--dfxml`). Lee
  imagen y mapa de solo lectura y escribe SOLO bajo `--out`, de forma
  atómica (tmp+fsync+rename): ficheros con su tamaño real preservado,
  tramos confirmados leídos de la imagen, huecos en ceros y declarados,
  borrados bajo `_borrados/` sin renombrar, manifiesto JSONL y DFXML
  (`MANIFIESTO.jsonl` / `MANIFIESTO.xml`) con IDs estables por objeto
  que enlazan las pasadas sucesivas (un objeto parcial se completa al
  completar su tramo en el mapa, manteniendo su ID), `byte_run` con
  ancla física y origen del metadato (primario/espejo/superviviente).
  Interrupción limpia: el objeto en curso se termina y se comita solo
  lo realmente escrito, con aviso de parcialidad reanudable. En FAT32
  además reconstruye nombres largos (LFN) y declara las cadenas de
  clústeres cortadas (bucle, clúster defectuoso o lectura fallida) en
  la razón de cada objeto.
- `recover` incorpora el tallado por firmas como último recurso
  (`--carve off|auto|full`, defecto `auto`): `auto` talla solo lo
  asignado sin dueño según la `$Bitmap`, los tramos que el mapa dejó
  pendientes y las regiones `--where A-B[,C-D]` que pida el operador;
  `full` recorre la imagen entera. Los objetos tallados se adjudican al
  dueño del solape máximo (heredan su nombre bajo `_tallados/`, y el
  dueño los registra en `tambien_toca`); los huérfanos toman nombre de
  las señales del propio objeto (número de fichero MakerNote,
  DateTimeOriginal o fecha de creación MP4, títulos internos) y, sin
  ninguna señal, van a un bucket declaradamente sin nombre bajo
  `_sin_nombre/`, nunca a un contador opaco. `--sigs F` reemplaza el
  juego base de firmas (una firma mal formada es aviso, no aborta);
  `--jobs N` (1..8) paraleliza el escáner sin cambiar el resultado.
  Sin NTFS ni FAT32 reconocibles, la reconstrucción guiada se degrada
  a tallado con aviso explícito de lo que se pierde. Inspirado
  conceptualmente en herramientas de carving como TestDisk/PhotoRec,
  sin derivar su código.
- `fs report … --runs`: vista JSONL por entrada de la `$MFT` con sus
  tramos de datos (buenos/pendientes/agotados) y daño porcentual.
- `fs ls` y `fs report` rellenan desde `$MFTMirr` los primeros registros
  que la `$MFT` perdió y etiquetan el origen de cada entrada; el límite
  real del espejo se declara en el informe.

## [0.5.0] - 2026-12-01

### Added

- Semántica de escritura: nuevas opciones `--sync
  off|checkpoint|every|sector` y `--compare off|on|auto`. Defaults de
  durabilidad por modo: `every` (descarga tras cada escritura) en
  `repair`/`refresh`/`regenerate`/`testwrite` sobre medio; `checkpoint` en
  `rescue`, con el orden fsync(destino) → mapfile en cada commit: el mapa
  no puede declarar sectores que el medio no haya llegado a persistir. Al
  cierre de cada pasada se aplica la máxima durabilidad del destino
  (fichero: fsync + `F_FULLFSYNC`; en nodos crudos `F_FULLFSYNC` no es
  soportado — se degrada a fsync y se declara). `--compare` omite la
  escritura física cuando el destino ya contiene exactamente esos bytes
  (unidades «ya buenas», contabilizadas sin fingir escritura; `auto` solo
  enciende en `refresh`/`regenerate` sobre medio sólido detectado). Un
  fallo de escritura o de descarga aborta la pasada limpiamente: estado y
  mapfile intactos, causa explícita y salida distinta de cero. Panel y
  resumen declaran la garantía realmente aplicada por destino y su coste
  medido en descargas.
- `fs`: capa lógica de solo lectura sobre una imagen o medio (o sobre una
  de sus particiones con `--partition N`). `regrow fs status` informa de
  firmas y tablas MBR/GPT (CRC del header y del array, con su backup), de
  la geometría y estructuras críticas de NTFS (`$MFT`, `$MFTMirr`, arranque
  de respaldo) y FAT32, y del estado —terminado, pendiente o agotado— de
  cada estructura según `--map`, leído del mapa y nunca deducido de
  intentos de lectura. Con el BPB NTFS ilegible, la geometría puede
  derivarse del espejo `$MFT`/`$MFTMirr`.
- `regrow fs ls <imagen> [--path RUTA]`: listado de directorios y ficheros
  leído de la `$MFT` sin montar nada. Cada entrada lleva su estado según el
  mapa y las marcas `[borrado]` (registro con marca de borrado; se reporta,
  no se recupera) y `[fixups dudosos]`. Un registro herido solo pierde ese
  registro: el recorrido sigue. Memoria acotada con `--max-entries`.
- `regrow fs report <imagen> --map M [--out F]`: informe JSONL con un
  registro por tramo pendiente: tramo, estado y los registros MFT y
  ficheros que lo tocan (referencia, nombre, ruta, tipo), más resumen.
- `maps dfxml <map> --out F.xml [--source ETIQUETA]`: evidencia forense en
  DFXML — un `byte_run` por tramo contiguo (offsets y longitudes en bytes,
  estado `finished`/`pending`/`exhausted`, huecos como pendientes), tamaño
  de sector y huella CRC32 del mapa. Legible por herramientas forenses
  externas; ningún orden de `maps` toca discos ni imágenes.
- Menú interactivo: opción `f` — fs status sobre el destino activo.

## [0.4.0] - 2026-11-24

### Added

- `maps`: operaciones entre mapfiles que nunca tocan discos ni imágenes.
  `status` (resumen por estado), `done` (test de rescate completo; sale 0 si
  está todo), `diff` (contrastar dos mapas; sale 1 si difieren, con
  `--finished-only` para mirar solo lo terminado), `merge --mode or|and|xor`
  (fusionar lo terminado de dos o más pasadas), `invert`, `complete`,
  `retype`, `shift`, `list` (exportar bloques como lista estilo badblocks o
  bitmap 1 bit/sector, BE/LE), `from-list` (crear un mapa desde una lista
  badblocks o un bitmap), e `import`/`export` de mapfiles de texto
  compatibles con ddrescue. Ningún orden escribe sobre medios.
- `maps annotate <map> --out <archivo>`: copia anotada del mapa — texto con
  cabecera de totales y *áreas de daño*, y una línea por tramo con estado,
  tamaño legible, porcentaje, área y reintentos. Las líneas conservan el
  formato de mapfile de texto (sigue siendo importable por ddrescue y por
  el propio regrow). Nunca reescribe su propia entrada y escribe de forma
  atómica.
- `maps status` incluye el recuento de áreas de daño (corridas contiguas del
  mismo estado pendiente, huecos sin mapear incluidos).

## [0.3.0] - 2026-11-21

### Added

- `rescue`: controles de ritmo al estilo ddrescue. `--rate-limit B` techo de
  bytes/s copiados a la imagen (sufijos K/M; `off`); al superarlo en una
  ventana de 1 s el rescate duerme hasta cerrarla — para convivir con una
  máquina en producción. `--min-read-rate N|auto`: en la fase directa, un
  bloque que se lee más despacio de N bytes/s (con `auto`, un décimo del
  ritmo medio alcanzado) NO se copia en ese momento: se avisa, queda
  pendiente y lo retrabajan las fases lentas (división/rascado), que sí
  aceptan lecturas lentas — la pasada rápida no acampa sobre la zona mala y
  ningún dato leído se descarta nunca. `--max-error-rate B`: si los intentos
  de lectura fallidos superan B bytes/s sostenidos, el rescate se detiene
  con el mapfile guardado. La línea de estado ahora muestra el ritmo
  (KiB/s) y los bloques lentos diferidos; el resumen los contabiliza.
- `rescue --requeue`: al reanudar, los tramos que el mapa daba por agotados
  (`/` en ddrescue) vuelven a pendientes con los reintentos reiniciados, de
  modo que el algoritmo completo les dé otra pasada entera. Encaja después
  de un `repair`/remap sobre el mismo disco: lo que antes no se leía puede
  responder ahora.
- `rescue --preview [N]`: el estado muestra el hex+ASCII (1..32 líneas,
  defecto 3) del último sector leído bien — comprobación visual de lo que
  está saliendo del cabezal, al estilo del `-P` de ddrescue.
  `rescue --log-rates RUTA`: una línea numérica por cada estado (segundos,
  sector, buenos, pendientes, bloques, KiB/s), apta para graficar el rescate.
- `rescue --generate-map`: herencias de `dd` (el `-G` de ddrescue) — el mapa se
  deduce de la imagen destino ya existente: un sector TODO-CERO se interpreta
  como «aún no rescatado» (se releerá del origen) y cualquier sector con al
  menos un byte distinto de cero se da por bueno y NO se releerá. Exige imagen
  existente y no combina con `--resume` ni con `--import-map`; la cabecera avisa
  de la ambigüedad (un cero legítimo se releerá sin pérdida; una basura ajena
  queda preservada como buena).
- `rescue|clone --skip-adaptive` (salto adaptativo, estilo `-K`): en la fase
  directa, tras cuatro bloques fallidos seguidos el rescate salta distancias
  crecientes en vez de seguir martillando el mismo clúster; lo saltado queda
  pendiente y lo retrabajan las fases lentas, y el resumen cuenta los saltos.

### Fixed

- `rescue`/`clone`: la fase de división ya no puede quedarse martillando para
  siempre un tramo totalmente ilegible. Cada pasada de división se re-derivaba
  del mapa, y en un tramo sin nada legible las dos mitades fallidas quedaban
  pendientes con los mismos reintentos: el mapa las fusionaba de vuelta al tramo
  original y la división repetía la misma bisección INDEFINIDAMENTE — horas
  tropezando el mismo clúster sin recuperar un solo sector. Ahora la bisección
  desciende acotada (hasta el tamaño de bloque) y cada trozo se intenta una
  sola vez: el rescate siempre termina.
- `rescue`/`clone`: el rascado recorre TODOS los sectores pendientes, no solo
  los que el azar de las fusiones del mapa había dejado como entradas de un
  sector. Los agotados (`Scraped`) vuelven a intentarse solo con `--requeue`,
  que es su puerta explícita. La fase avisa cuántos sectores le faltan: es la
  cara del rescate — cuesta un intento por sector pendiente.
- `rescue`/`clone`: las pausas de `--retry-wait` se aplican solo tras un fallo
  laborioso (el medio tardó un segundo o más en devolver el error, señal de que
  el cabezal estuvo aguantando el intento). Dormir también tras cada error
  inmediato del firmware multiplicaba el tiempo de un dominio grande por el
  valor de `--retry-wait` sin proteger nada.

### Security

- Dispositivos crudos en Linux: las escrituras por fin llevan `O_SYNC` de
  verdad (el valor que usábamos era `O_NONBLOCK`; un test deriva ahora los
  números oficiales para no repetirlo). Todo intento de escritura abre además
  con `O_EXCL` — el kernel rechaza con mensaje claro escribir sobre un disco
  montado o retenido en exclusivo — y `BLKROGET` avisa de medios con bloqueo
  físico de escritura. Tras cada sector reescrito y al cerrar el dispositivo
  se ejecuta `BLKFLSBUF`, que invalida la caché de bloques del kernel: ningún
  lector posterior (nuestra verificación, el SO al remontar, otra
  herramienta) verá contenido anterior a nuestras reescrituras.
- La puerta «nunca escribir sobre un disco montado» es ahora universal: la
  aplica la capa de dispositivo a todo intento de escritura (CLI y menú,
  repair/refresh/regenerate/testwrite), no solo a `testwrite`.
- `--verify` (prescan/speedtest, y el prescan dentro de scan/repair): los
  bloques se comprueban con la lectura de verificación del firmware, sin
  transferir su contenido por el bus. Requiere nodo de disco ENTERO y punta
  que lo soporte; donde no está disponible el programa degrada
  automáticamente a lecturas normales y lo dice en cabecera — un medio «no
  soportado» jamás se registra como sector dañado. `--timeout S` fija el
  plazo de cada comando directo (defecto 30 s); si un medio tarda
  legítimamente lo indica y sugiere subirlo.
- Al cerrar un dispositivo donde se escribió, además del vaciado del SO se
  envía FLUSH CACHE al propio disco (solo si la sesión escribió de verdad:
  una pasada de puro rescate no le manda ninguna orden).
- Forense ATA de solo lectura (donde hay paso directo sobre el disco entero):
  el propio medio se identifica — modelo, firmware, capacidad de usuario y
  máximo nativo, conjuntos HPA/DCO/AAM/APM y nivel acústico recomendado. El
  verbo `smart` lo muestra (incluso sin SMART disponible) y las pasadas
  scan/repair/refresh/regenerate llevan una línea compacta en cabecera. Un
  Host Protected Area activo se avisa con los sectores ocultos; regrow jamás
  modifica HPA/DCO ni el configuration overlay.
- Verbo nuevo `sanitize <block-erase|block-erase-enhanced|crypto-erase|overwrite>`:
  saneado completo del medio físico, DELEGADO a las herramientas del sistema
  (smartctl o hdparm en Linux; en macOS/Windows queda documentado, no
  ejecutado). Doble confirmación obligatoria (--allow-data-loss + teclear
  SANEAR, o --yes en uso no interactivo) y jamás sobre un disco montado.
- `speedtest --seek`: perfil de tiempos de posicionamiento — 256 lecturas de
  un sector en posiciones aleatorias del rango, cronometradas una a una, con
  media, mediana, p95 y máximo en ms y los cinco sondeos más lentos. Las
  posiciones son reproducibles (misma semilla: el benchmark se puede comparar
  consigo mismo). Solo lectura; la rotación del medio (SMART) se muestra en
  cabecera cuando está disponible, para dar contexto a las cifras.
- Verbo nuevo `clone --from PATH --raw N | --dev PATH`: clona sector a sector
  un origen (imagen .raw o nodo crudo) a un DESTINO crudo con las mismas fases
  y el mapfile reanudable del rescate — la forma ddrescue de devolver los
  datos a un disco de reemplazo o copiar disco a disco. Puertas: jamás sobre
  el mismo disco (o una partición del origen), jamás sobre un disco montado,
  tamaño del destino suficiente para el rango, y confirmación destructiva
  doble (--allow-data-loss + --no-backup + teclear CLONAR, o --yes). El
  destino no recibe sidecar (documentado): para conservar lo que había,
  rescátalo antes a una imagen. `--verify` en clone relee y contrasta cada
  bloque recién escrito; un destino que miente aborta con el mapa guardado.
  `--resume`, `--requeue`, `--rate-limit`, `--min-read-rate`, techo de
  temperatura y el registro de tasas del rescate aplican igual.

## [0.2.0] - 2026-11-21

### Added

- `testwrite`: battery multi-patrón de superficie. Por cada sector objetivo
  guarda su contenido (sidecar `--backup`), escribe 0x00, 0xAA, 0x55 y 0xFF
  releyendo y comparando cada patrón, y al final restaura el contenido
  original verificándolo. Discrimina ilegibles (`B`), ruta de escritura
  defectuosa (`W`) y sectores MARGINALES (`M`): escriben y restauran bien
  pero fallan con algún patrón — sanos hoy, sospechosos mañana. Funciona
  sobre rangos completos o, con `--import-map`, solo sobre los tramos
  pendientes de un mapa (quirúrgico). Puertas: nunca sobre un dispositivo
  montado; exige `--backup` o `--allow-data-loss`; en SSD rige el mismo
  aviso de desgaste que `regenerate`. Los flags `W`/`M` aparecen en
  `DISKn.LOG`, en el mapa de calor `surfmap` y en el panel vivo.

- `rescue`: rescate disco→imagen por fases (bloques directos con saltos,
  división binaria, rascado sector a sector y pasada inversa). Destino
  disperso; el mapa binario propio (escritura atómica + CRC32) permite
  reanudar con `--resume` sin releer un solo sector bueno.
- Importación/exportación de mapfiles de texto compatibles con GNU ddrescue
  (`--import-map`, `--export-map`): continuar un rescate hecho por otra
  herramienta sin tocar nunca lo ya recuperado.
- `selftest`: lanzar autopruebas SMART (corta, extendida, conveyance) y
  leer su registro.
- `surfmap`: mapa de calor HTML sector a sector a partir de los registros
  de escaneo.
- Ctrl+C y `kill` abortan la pasada de forma limpia también sin terminal
  (SIGINT/SIGTERM): checkpoint y mapfile quedan guardados.
- `--retry-wait S`: segundos de descanso entre reintentos y tras bloque
  fallido en `rescue` (defecto 2; 0 desactiva las pausas).
- `--max-temp C` también en `rescue`: pausa al superar el umbral, reanuda
  al enfriar 2 °C, aborta con el mapa guardado si no enfría en 10 min.
- El progreso (checkpoint del escaneo y mapfile del rescate) se reescribe
  cada ≤60 s aunque el medio vaya extremadamente lento.
- `rescue` respalda cada sector ANTES de sobrescribirlo en la imagen: sidecar
  disperso `<imagen>.respaldo` al mismo LBA; si el respaldo falla, el rescate
  se detiene sin tocar más la imagen. `--backup-file R` / `--no-backup`.
- `surfmap` puede dibujar el estado completo desde un mapfile de texto
  (`surfmap --import-map mapa.log --sectors N`): mapa rescatado/pendiente/
  rascado con tooltips por celda y tabla de los tramos pendientes más grandes.
  Con ventana de zoom (`--start A --end B`) dibuja un clúster a resolución de
  megabytes y lista todos sus tramos con los sectores exactos.
- `rescue --fill-from <donante>`: relleno aditivo de los huecos pendientes de
  una imagen desde una segunda copia del origen (archivo). Con `--donor-map`
  solo se copia lo que el mapa del donante certifica como bueno; sin mapa del
  donante se filtran los sectores todo-cero (un hueco y un cero son
  indistinguibles en un archivo), con `--allow-zeros` como excepción explícita.
  Mismas protecciones que el rescate: respaldo sidecar previo, mapfile
  atómico, y los tramos ya buenos de la imagen jamás se reescriben.
- Línea de estado periódica también cuando no hay terminal.
- Pasada **quirúrgica** en `scan`/`repair`/`refresh`/`regenerate` con
  `--import-map`: la pasada recorre SOLO los tramos que un mapfile de texto
  ajeno deja pendientes (lo ya bueno no se lee ni se escribe) y anota el
  resultado en un mapfile propio (`--map`; defecto `<mapfile-ajeno>.regrow.map`):
  lo reescrito y verificado pasa a bueno, y lo que sigue malo queda pendiente
  con un reintento más contabilizado. Los tramos se guardan en `DISKn.ranges`,
  de modo que `--resume` los retoma sin volver a dar el mapfile; una reanudación
  de una pasada quirúrgica no cae nunca al barrido continuo. El porcentaje y el
  ETA se miden sobre los sectores pendientes, no sobre el disco entero.

### Fixed

- Mapfiles de ddrescue: las posiciones se leían como sectores cuando el
  formato usa bytes, y se usaba la leyenda de estados obsoleta (anterior a
  ddrescue 1.23). Ahora las unidades y los estados (`+ - ? * /`) se tratan
  como en el formato real, verificado contra ddrescue 1.29; la exportación
  emite ese mismo formato, legible por ddrescue y ddrescuelog.
- La respuesta al Ctrl+C dentro de bloques lentos (clusters de sectores
  dañados) era solo entre bloques; ahora se comprueba por sector.

## [0.1.0] - 2026-11-19

### Added

- Primera versión pública: escaneo y reparación de sectores crudos desde el
  SO anfitrión (macOS, Linux, Windows) sin disquete de arranque.
- Lectura de dispositivos nativos (`/dev/rdiskN`, `/dev/sdX`,
  `\\.\PhysicalDriveN`), registro de escaneo en formato HDDSTAT y consulta
  SMART.
