//! Catálogo central de textos de interfaz: filas `clave → EN → ES` compiladas.
//! Std puro y siempre compilado: el menú degradado y la CLI lo usan incluso
//! sin la feature `ui`. La gramática máquina (log/mapfile/state/tokens) JAMÁS
//! pasa por aquí.
//!
//! Idioma: override `--lang` gana; si no, locale del entorno (LC_ALL tiene
//! precedencia POSIX sobre LANG; `es*` ⇒ español; cualquier otra cosa ⇒ inglés).

use std::sync::OnceLock;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Lang {
    En,
    Es,
}

/// Filas (clave, EN, ES). La fila EN es la fuente; ES su espejo.
pub const TEXTOS: &[(&str, &str, &str)] = &[
    (
        "flag_lang_usage",
        "  --lang es|en          language for interface text (default: en)",
        "  --lang es|en          idioma de los textos de interfaz (por defecto: en)",
    ),
    (
        "lang_err",
        "error: unsupported language {0} (use es or en)",
        "error: idioma no soportado {0} (use es o en)",
    ),
    (
        "degrade_notice",
        "note: non-interactive or tiny terminal: text menu (same engine, same guarantees)",
        "aviso: terminal no interactiva o diminuta: menú de texto (mismo motor, mismas garantías)",
    ),
    ("usage",
     "usage: regrow                    opens the interactive menu (bare startup)\n  regrow <scan|repair|refresh|regenerate|testwrite|prescan|speedtest> <image> [options]\n  regrow <…> --raw N [options]\n  regrow <…> --dev PATH [options]\n  regrow smart --raw N | --dev PATH\n  regrow selftest <status|short|long|conveyance|abort> --raw N | --dev PATH\n  regrow sanitize <block-erase|block-erase-enhanced|crypto-erase|overwrite> --raw N | --dev PATH\n                     full sanitize of the physical media, DELEGATED to the system's\n                     tools (may take hours; irreversible). Requires\n                     --allow-data-loss and a second confirmation: type SANITIZE\n                     when asked, or --yes in non-interactive use. Never on\n                     a mounted disk. On macOS/Windows the delegation is documented.\n  regrow clone --from PATH --raw N | --dev PATH [options]\n                     sector-by-sector cloning (ddrescue form): the source (--from, .raw\n                     image or raw node) is copied to the raw DESTINATION with the phases and the\n                     resumable mapfile of rescue. irreversible on the destination:\n                     requires --allow-data-loss + --no-backup (no sidecar on a disk)\n                     + a second confirmation (type CLONE, or --yes). Never on the\n                     same disk nor on a mounted one. --verify here re-reads and\n                     contrasts what was written; --resume continues through the map.\n  regrow rescue <destination-image> --raw N | --dev PATH [options]\n  regrow surfmap --id N [--log-dir D] [--sectors N] [--cells N] [--out F]\n  regrow maps <status|done|diff|merge|invert|complete|retype|shift|annotate|dfxml|list|from-list|import|export>\n                     operations between mapfiles that never touch disks or images:\n                     merge what two passes finished (--mode or|and|xor),\n                     contrast maps (diff; exits 1 if they differ), summary (status),\n                     full-rescue test (done; exits 0 if everything is done),\n                     annotate a map as commented text (annotate), and\n                     import/export badblocks-style lists and bitmaps.\n                     `regrow maps` alone describes each order.\n  regrow fs <status|ls|report> <image|--raw N|--dev PATH> [--map M] [--partition N]\n                     READ-ONLY logical layer: signatures and layout (MBR/GPT,\n                     NTFS/FAT32) with state according to the map, listing of the $MFT without\n                     mounting, and a JSONL report of the metadata that dies in each\n                     pending range. Never writes to media or images.\n                     `regrow fs` alone describes each order.\n  regrow recover <image> --map M --out DIR [--partition N] [--carve off|auto|full]\n                     [--where A-B[,C-D]] [--sigs F] [--jobs N] [--manifest F] [--dfxml F]\n                     forensic reconstruction guided by metadata (NTFS and FAT32) with\n                     signature carving as a last resort: reads image and\n                     map; writes ONLY under --out, with size preserved, holes\n                     declared, a JSONL manifest and DFXML with stable IDs per\n                     object. Never writes to the image nor to the map; cleanly abortable\n                     and resumable. `regrow recover` alone describes the order.\n  regrow menu [image|--raw N|--dev PATH] [options]\n  --start N          first sector (default 0)\n  --end N            last exclusive sector (default: total)\n  --id N             records identifier DISK n (default: N of --raw, else 1)\n  --log-dir D        records directory (default diskstats)\n  --merge            merge with the existing DISKn.LOG\n  --no-log           do not write records\n  --delay-ms N       delay threshold (T4 band) in ms (default 200)\n  --latency a,b,c,d  latency bands in ms, strictly increasing\n                     (default 5,20,50,200); 'off' disables the classification\n                     (delays only count, no flag in the log)\n  --backup DIR       save in DIR/DISKn.bak.raw the content of the problematic\n                     sectors before rewriting them\n  --allow-data-loss  write zeros over unreadables to force their\n                     reallocation by the firmware (destructive; by default NO)\n  --prescan          explicitly enable the prior bulk sweep\n                     in repair/refresh (in scan it comes enabled by default)\n  --bulk N           sectors per bulk sweep block: 128, 256, 512\n                     or 1024 (default 1024 = 512 KiB); a damaged block\n                     degrades to 128-sector sub-blocks, which are the only\n                     ones isolated sector by sector\n  --no-prescan       disable in scan the prior bulk sweep (by\n                     default it comes enabled)\n  --no-prefetch      bulk sweep without an anticipatory reader thread. The thread\n                     reads the next block on its own and times\n                     each read on the media; with --verify it stays\n                     disabled always\n  --jobs N           continuous scan in parallel on SOLID media\n                     detected (SSD/NVMe): N threads over contiguous\n                     ranges aligned to the bulk block (ceiling 4; without the flag the engine uses 2).\n                     The checkpoint advances only through the prefix common to all\n                     threads. On mechanical or unconfirmed media it is rejected:\n                     several threads only dispute the head. Outside continuous\n                     scanning (surgery or other modes) the pass is single-threaded\n                     and a notice is printed\n  --verify           (prescan/speedtest) check sectors without transferring\n                     their content (firmware read verification).\n                     Requires the WHOLE disk node and tip support;\n                     if the media does not expose it, degrades to normal reads\n                     (it never marks that as a damaged sector)\n  --timeout S        deadline in seconds for each direct command (default 30)\n  --seek             (speedtest) positioning probe mode: 256 one-sector reads at\n                     random positions of the range, timed one at\n                     a time (mean/median/p95 in ms; reproducible positions). Read\n                     only; shows the media's rotation from SMART when it is\n                     available.\n  --resume           resume the interrupted pass from DISKn.state\n                     (in the menu it is offered only if the unit has one)\n  --max-temp C       pause the pass (scan/repair/refresh/rescue) if the disk\n                     exceeds C °C (uses smartctl)\n  --ssd-wear-ok      allow regenerate on solid media (SSD/NVMe):\n                     rewriting healthy pages wears the NAND with no benefit\n  --sync L           durability of the writes: off | checkpoint |\n                     every | sector. `every` flushes after each write\n                     at the phase's natural unit on the drive: sector in the\n                     surgical modes, a 256-sector block in regenerate.\n                     `sector` flushes after each physical sector, even\n                     inside a block: maximum remapping pressure, and\n                     it turns off bulk write. Default: every in\n                     repair/refresh/regenerate/testwrite over media;\n                     checkpoint in rescue (flush ALWAYS before\n                     committing the mapfile)\n  --compare L        compare before writing: off | on | auto.\n                     Auto (default): ON only in refresh/regenerate\n                     over detected solid media; OFF in repair\n                     (writing is the goal) and in the battery\n  testwrite          multi-pattern battery (00/AA/55/FF + verified restoration):\n                     surgical with --import-map (requires --backup or --allow-data-loss);\n                     in full range requires --backup or --allow-data-loss; never on\n                     a mounted device. New flags: W bad write path, M marginal\n  --block N          (rescue) sectors per block of the direct phase (default 128 = 64 KiB)\n  --retry N          (rescue) attempts per failed sector in the scrape (default 3)\n  --retry-wait S     (rescue) rest seconds after a laborious failure\n                     (the media took 1 s or more to fail): the head appreciates\n                     pausing (default 2; 0 = no pauses). An immediate error from the\n                     firmware does not cause a pause: sleeping after each dead block\n                     only adds hours without protecting anything\n  --backup-file R    (rescue) sidecar where to back up each sector before\n                     overwriting it (default: <image>.respaldo)\n  --no-backup        (rescue) disable the backup — not recommended\n  --rate-limit B     (rescue) ceiling of bytes/s copied to the image (suffixes\n                     K/M; 'off'); when exceeded it sleeps until the window closes —\n                     to coexist with a machine in production\n  --min-read-rate N  (rescue) in the direct phase, a block read more\n                     slowly than N bytes/s (or 'auto' = a tenth of the mean\n                     rate) is NOT copied at that moment: it stays pending and the\n                     slow phases retry it, which accept slow reads\n  --max-error-rate B (rescue) stop with the mapfile saved if failed attempts\n                     exceed B bytes/s sustained\n  --requeue          (rescue) when resuming, the ranges the map had written\n                     off return to pending for another whole pass\n  --preview [N]      (rescue) advance on screen (1..32 lines, default 3) the\n                     hex+ASCII of the last well-read sector\n  --log-rates PATH   (rescue) record the pace in a file: one line\n                     per state, numeric columns fit for graphs\n  --generate-map     (rescue) dd heritages (-G style): deduce the map from the\n                     existing destination image — all-zero = pending (re-read from\n                     the source), non-zero = good (it will not be re-read). Requires an existing image;\n                     does not combine with --resume nor --import-map\n  --skip-adaptive    (rescue/clone) adaptive skip (-K style): after 4 consecutive\n                     failed blocks the direct phase jumps growing distances\n                     instead of hammering the cluster; what is skipped is retried by the\n                     slow phases\n  --no-reverse       (rescue) disable the final reverse pass\n  --map F            regrow's own mapfile: in rescue the destination\n                     image's one (default: <destination-image>.map); in passes\n                     with --import-map, the result map\n                     (default: <foreign-mapfile>.regrow.map)\n  --export-map F     (rescue) additionally export the map as compatible text\n  --import-map F     (rescue) continue from a foreign text mapfile\n                     (rescue: the positional path is the DESTINATION sparse IMAGE;\n                     the source is ALWAYS --raw/--dev; --resume resumes non-linearly)\n                     (scan/repair/refresh/regenerate/testwrite) SURGICAL PASS: the\n                     pass walks ONLY the ranges that map leaves\n                     pending (the good is neither read nor written) and annotates the\n                     repaired in --map; the ranges stay in DISKn.ranges and\n                     --resume takes them back without giving the mapfile again\n  --from PATH        (clone) the clone's source: .raw image or device node\n  --fill-from F      (rescue) fill mode: complete the pending holes of the\n                     image from a SECOND COPY of the source (donor, file).\n                     It does not need --raw/--dev; the image's `+` are never touched;\n                     without --donor-map the donor's all-zero sectors are not written\n  --donor-map F      (rescue/fill) the donor's mapfile (own or ddrescue-style\n                     text): only what its map marks as good is copied\n  --allow-zeros      (rescue/fill) also copy the donor's all-zero sectors\n  --sectors N        (surfmap) the map's domain; if missing, it is taken from DISKn.state\n  --cells N          (surfmap) resolution 16..8192 (default 1024)\n  --raw N            native raw unit (root/admin required)\n  --dev PATH         explicit raw device path\n  --lang es|en        language of the interface text (default: en;\n                     an es-* system locale also activates it)\n  --version          version and license\n  In the menu, --start/--end fix the range without asking; if not, it is asked on each pass.\n  ReGrow © 2026 TuckerDS — free software under the GPL-3.0-or-later license,\n  with no guarantee of use (see LICENSE).",
     "uso: regrow                    abre el menú interactivo (arranque pelado)\n\
         \x20 regrow <scan|repair|refresh|regenerate|testwrite|prescan|speedtest> <imagen> [opciones]\n\
         \x20 regrow <…> --raw N [opciones]\n\
         \x20 regrow <…> --dev PATH [opciones]\n\
         \x20 regrow smart --raw N | --dev PATH\n\
         \x20 regrow selftest <status|short|long|conveyance|abort> --raw N | --dev PATH\n\
         \x20 regrow sanitize <block-erase|block-erase-enhanced|crypto-erase|overwrite> --raw N | --dev PATH\n\
         \x20                    saneado completo del medio físico, DELEGADO a las herramientas\n\
         \x20                    del sistema (puede tardar horas; irreversible). Exige\n\
         \x20                    --allow-data-loss y segunda confirmación: escribir SANEAR\n\
         \x20                    cuando se pida, o --yes en uso no interactivo. Jamás sobre\n\
         \x20                    un disco montado. En macOS/Windows documenta la delegación.\n\
         \x20 regrow clone --from PATH --raw N | --dev PATH [opciones]\n\
         \x20                    clonar sector a sector (forma ddrescue): el origen (--from, imagen\n\
         \x20                    .raw o nodo crudo) se copia al DESTINO crudo con las fases y el\n\
         \x20                    mapfile reanudable del rescate. irreversible sobre el destino:\n\
         \x20                    exige --allow-data-loss + --no-backup (sin sidecar en un disco)\n\
         \x20                    + segunda confirmación (escribir CLONAR, o --yes). Nunca sobre el\n\
         \x20                    mismo disco ni sobre uno montado. --verify aquí relee y\n\
         \x20                    contrastea lo escrito; --resume reanuda por el mapa.\n\
         \x20 regrow rescue <imagen-destino> --raw N | --dev PATH [opciones]\n\
         \x20 regrow surfmap --id N [--log-dir D] [--sectors N] [--cells N] [--out F]\n\
         \x20 regrow maps <status|done|diff|merge|invert|complete|retype|shift|annotate|dfxml|list|from-list|import|export>\n\
         \x20                    operaciones entre mapfiles que nunca tocan discos ni imágenes:\n\
         \x20                    fusionar lo terminado de dos pasadas (--mode or|and|xor),\n\
         \x20                    contrastar mapas (diff; sale 1 si difieren), resumen (status),\n\
         \x20                    test de rescate completo (done; sale 0 si está todo),\n\
         \x20                    anotar un mapa como texto comentado (annotate), y\n\
         \x20                    importar/exportar listas estilo badblocks y bitmaps.\n\
         \x20                    `regrow maps` a secas describe cada orden.\n\
         \x20 regrow fs <status|ls|report> <imagen|--raw N|--dev PATH> [--map M] [--partition N]\n\
         \x20                    capa lógica de SOLO LECTURA: firmas y layout (MBR/GPT,\n\
         \x20                    NTFS/FAT32) con estado según el mapa, listado de la $MFT sin\n\
         \x20                    montar, e informe JSONL de los metadatos que mueren en cada\n\
         \x20                    tramo pendiente. Nunca escribe en medios ni imágenes.\n\
         \x20                    `regrow fs` a secas describe cada orden.\n\
         \x20 regrow recover <imagen> --map M --out DIR [--partition N] [--carve off|auto|full]\n\
         \x20                    [--where A-B[,C-D]] [--sigs F] [--jobs N] [--manifest F] [--dfxml F]\n\
         \x20                    reconstrucción forense guiada por metadatos (NTFS y FAT32) con\n\
         \x20                    tallado por firmas como último recurso: lee imagen y\n\
         \x20                    mapa; escribe SOLO bajo --out, con tamaño preservado, huecos\n\
         \x20                    declarados, manifiesto JSONL y DFXML con IDs estables por\n\
         \x20                    objeto. Jamás escribe en la imagen ni en el mapa; abortable\n\
         \x20                    limpio y reanudable. `regrow recover` a secas describe la orden.\n\
         \x20 regrow menu [imagen|--raw N|--dev PATH] [opciones]\n\
         \x20 --start N          primer sector (def 0)\n\
         \x20 --end N            último sector exclusivo (def: total)\n\
         \x20 --id N             identificador de registros DISK n (def: N de --raw, si no 1)\n\
         \x20 --log-dir D        directorio de registros (def diskstats)\n\
         \x20 --merge            fusionar con el DISKn.LOG existente\n\
         \x20 --no-log           no escribir registros\n\
         \x20 --delay-ms N       umbral de retardo (banda T4) en ms (def 200)\n\
         \x20 --latency a,b,c,d  bandas de latencia en ms, estrictamente crecientes\n\
         \x20                    (def 5,20,50,200); 'off' desactiva la clasificación\n\
         \x20                    (los retardos solo cuentan, sin flag en el log)\n\
         \x20 --backup DIR       respaldar en DIR/DISKn.bak.raw el contenido de los\n\
         \x20                    sectores problemáticos antes de reescribirlos\n\
         \x20 --allow-data-loss  escribir ceros sobre ilegibles para forzar su\n\
         \x20                    reasignación por el firmware (destructivo; por defecto NO)\n\
         \x20 --prescan          habilitar explícitamente el barrido bulk previo\n\
         \x20                    en repair/refresh (en scan viene activado por defecto)\n\
         \x20 --bulk N           sectores por bloque de barrido bulk: 128, 256, 512\n\
         \x20                    o 1024 (def 1024 = 512 KiB); un bloque damnificado\n\
         \x20                    se degrada a sub-bloques de 128, que son los únicos\n\
         \x20                    aislados sector a sector\n\
         \x20 --no-prescan       desactiva en scan el barrido bulk previo (por\n\
         \x20                    defecto viene activado)\n\
         \x20 --no-prefetch      barrido bulk sin hebra lectora anticipada. La hebra\n\
         \x20                    lee el bloque siguiente por su cuenta y cronometra\n\
         \x20                    cada lectura en el medio; con --verify queda\n\
         \x20                    desactivada siempre\n\
         \x20 --jobs N           escaneo continuo en paralelo sobre medio SÓLIDO\n\
         \x20                    detectado (SSD/NVMe): N hebras sobre tramos contiguos\n\
         \x20                    alineados al bloque bulk (techo 4; sin flag el motor usa 2).\n\
         \x20                    El checkpoint avanza solo por el prefijo común a todas las\n\
         \x20                    hebras. En mecánico o medio sin confirmar se rechaza:\n\
         \x20                    varias hebras solo disputan el cabezal. Fuera del escaneo\n\
         \x20                    continuo (bisturí u otros modos) la pasada es mono-hilo\n\
         \x20                    y se avisa\n\
         \x20 --verify           (prescan/speedtest) comprobar sectores sin transferir\n\
         \x20                    su contenido (lectura de verificación del firmware).\n\
         \x20                    Requiere nodo de disco ENTERO y soporte de la punta;\n\
         \x20                    si el medio no lo expone degrada a lecturas normales\n\
         \x20                    (nunca marca eso como sector dañado)\n\
         \x20 --timeout S        plazo en segundos de cada comando directo (def 30)\n\
         \x20 --seek             (speedtest) modo sondeo de posicionamiento: 256 lecturas de un\n\
         \x20                    sector en posiciones aleatorias del rango, cronometradas una a\n\
         \x20                    una (media/mediana/p95 en ms; posiciones reproducibles). Solo\n\
         \x20                    lectura; muestra la rotación del medio desde SMART cuando está\n\
         \x20                    disponible.\n\
         \x20 --resume           retomar la pasada interrumpida desde DISKn.state\n\
         \x20                    (en el menú se ofrece solo si la unidad tiene una)\n\
         \x20 --max-temp C       pausar la pasada (scan/repair/refresh/rescue) si el disco\n\
         \x20                    supera C °C (usa smartctl)\n\
         \x20 --ssd-wear-ok      permitir regenerate sobre medio sólido (SSD/NVMe):\n\
         \x20                    reescribir páginas sanas desgasta la NAND sin beneficio\n\
         \x20 --sync L           durabilidad de las escrituras: off | checkpoint |\n\
         \x20                    every | sector. `every` descarga tras cada escritura\n\
         \x20                    en la unidad natural de la fase: sector en los modos\n\
         \x20                    quirúrgicos, bloque de 256 sectores en regenerate.\n\
         \x20                    `sector` descarga tras cada sector físico, incluso\n\
         \x20                    dentro de un bloque: máxima presión remapeante, y\n\
         \x20                    apaga la escritura bulk. Default: every en\n\
         \x20                    repair/refresh/regenerate/testwrite sobre medio;\n\
         \x20                    checkpoint en rescue (descarga SIEMPRE antes de\n\
         \x20                    comitar el mapfile)\n\
         \x20 --compare L        comparar antes de escribir: off | on | auto.\n\
         \x20                    Auto (default): ON solo en refresh/regenerate\n\
         \x20                    sobre medio sólido detectado; OFF en repair\n\
         \x20                    (escribir es el objetivo) y en la battery\n\
         \x20 testwrite          battery multi-patrón (00/AA/55/FF + restauración verificada):\n\
         \x20                    quirúrgica con --import-map (exige --backup o --allow-data-loss);\n\
         \x20                    en rango completo exige --backup o --allow-data-loss; nunca sobre\n\
         \x20                    un dispositivo montado. Flags nuevos: W escritura mala, M marginal\n\
         \x20 --block N          (rescue) sectores por bloque de la fase directa (def 128 = 64 KiB)\n\
         \x20 --retry N          (rescue) tentativas por sector fallido en el rascado (def 3)\n\
         \x20 --retry-wait S     (rescue) segundos de descanso tras un fallo LABORIOSO\n\
         \x20                    (el medio tardó 1 s o más en fallar): el cabezal agradece\n\
         \x20                    pausar (def 2; 0 = sin pausas). Un error inmediato del\n\
         \x20                    firmware no provoca pausa: dormir tras cada bloque muerto\n\
         \x20                    solo añade horas sin proteger nada\n\
         \x20 --backup-file R    (rescue) sidecar donde respaldar cada sector antes de\n\
         \x20                    sobrescribirlo (def: <imagen>.respaldo)\n\
         \x20 --no-backup        (rescue) desactivar el respaldo — no recomendado\n\
         \x20 --rate-limit B     (rescue) techo de bytes/s copiados a la imagen (sufijos\n\
         \x20                    K/M; 'off'); al superarlo duerme hasta cerrar la ventana —\n\
         \x20                    para convivir con una máquina en producción\n\
         \x20 --min-read-rate N  (rescue) en la fase directa, un bloque que se lea más\n\
         \x20                    despacio de N bytes/s (o 'auto' = décima parte del ritmo\n\
         \x20                    medio) NO se copia en ese momento: queda pendiente y lo\n\
         \x20                    retrabajan las fases lentas, que aceptan lecturas lentas\n\
         \x20 --max-error-rate B (rescue) detener con el mapfile guardado si los intentos\n\
         \x20                    fallidos superan B bytes/s sostenidos\n\
         \x20 --requeue          (rescue) al reanudar, los tramos que el mapa daba por\n\
         \x20                    agotados vuelven a pendientes para otra pasada entera\n\
         \x20 --preview [N]      (rescue) avanzar en pantalla (1..32 líneas, def 3) el\n\
         \x20                    hex+ASCII del último sector leído bien\n\
         \x20 --log-rates RUTA   (rescue) registrar el ritmo en un archivo: una línea\n\
         \x20                    por estado, columnas numéricas aptas para gráficas\n\
         \x20 --generate-map     (rescue) herencias de dd (estilo -G): deducir el mapa de la\n\
         \x20                    imagen destino existente — todo-cero = pendiente (se relee del\n\
         \x20                    origen), no-cero = bueno (no se releerá). Exige imagen existente;\n\
         \x20                    no combina con --resume ni --import-map\n\
         \x20 --skip-adaptive    (rescue/clone) salto adaptativo (estilo -K): tras 4 bloques\n\
         \x20                    fallidos seguidos la fase directa salta distancias crecientes\n\
         \x20                    en vez de martillar el clúster; lo saltado lo retrabajan las\n\
         \x20                    fases lentas\n\
         \x20 --no-reverse       (rescue) desactivar la pasada inversa final\n\
         \x20 --map F            mapfile propio: en rescue el de la imagen\n\
          \x20                    destino (def: <imagen-destino>.map); en las pasadas\n\
          \x20                    con --import-map, el mapa de resultados\n\
          \x20                    (def: <mapfile-ajeno>.regrow.map)\n\
         \x20 --export-map F     (rescue) exportar además el mapa en texto compatible\n\
         \x20 --import-map F     (rescue) continuar desde un mapfile de texto ajeno\n\
         \x20                    (rescue: la ruta posicional es la IMAGEN DESTINO sparse;\n\
         \x20                    el origen es SIEMPRE --raw/--dev; --resume retoma no linealmente)\n\
          \x20                    (scan/repair/refresh/regenerate/testwrite) PASADA QUIRÚRGICA: la\n\
          \x20                    pasada recorre SOLO los tramos que ese mapa deja\n\
          \x20                    pendientes (lo bueno no se lee ni se escribe) y anota lo\n\
          \x20                    reparado en --map; los tramos quedan en DISKn.ranges y\n\
          \x20                    --resume los retoma sin volver a dar el mapfile\n\
         \x20 --from PATH        (clone) origen del clonado: imagen .raw o nodo de dispositivo\n\
         \x20 --fill-from F      (rescue) modo relleno: completar los huecos pendientes de la\n\
         \x20                    imagen desde una SEGUNDA COPIA del origen (donante, archivo).\n\
         \x20                    No necesita --raw/--dev; los `+` de la imagen jamás se tocan;\n\
         \x20                    sin --donor-map no se escriben sectores todo-cero del donante\n\
         \x20 --donor-map F      (rescue/fill) mapfile del donante (propio o texto estilo\n\
         \x20                    ddrescue): solo se copia lo que su mapa marca como bueno\n\
         \x20 --allow-zeros      (rescue/fill) copiar también los sectores todo-cero del donante\n\
         \x20 --sectors N        (surfmap) dominio del mapa; si falta, se toma del DISKn.state\n\
         \x20 --cells N          (surfmap) resolución 16..8192 (def 1024)\n\
         \x20 --raw N            unidad crudo nativa (root/admin requerido)\n\
         \x20 --dev PATH         ruta explícita de dispositivo crudo\n\
         \x20 --lang es|en        idioma de los textos de interfaz (por defecto: en;\n\
         \x20                    locale es-* del sistema también lo activa)\n\
         \x20 --version          versión y licencia\n\
         \x20 En menú, --start/--end fijan el rango sin preguntar; si no, se pregunta en cada pasada.\n\
         \x20 ReGrow © 2026 TuckerDS — software libre bajo licencia GPL-3.0-or-later,\n\
         \x20 sin garantía de uso (ver LICENSE)."),
    ("opt_needs_value",
     "error: {0} needs a value",
     "error: {0} necesita valor"),
    ("opt_invalid_value",
     "error: invalid value for {0}: {1}",
     "error: valor inválido para {0}: {1}"),
    ("opt_invalid_value_rate",
     "error: invalid value for {0}: {1} (bytes/s, K or M suffixes, or 'off')",
     "error: valor inválido para {0}: {1} (bytes/s, sufijos K o M, u 'off')"),
    ("min_read_needs_value",
     "error: --min-read-rate needs a value ('auto', bytes/s with K/M suffixes, or 'off')",
     "error: --min-read-rate necesita valor ('auto', bytes/s con sufijos K/M, u 'off')"),
    ("hex_seen_at",
     "  seen at sector {0}:\n",
     "  visto en el sector {0}:\n"),
    ("latency_needs_four",
     "error: --latency needs four strictly increasing ms thresholds (e.g. 5,20,50,200) or 'off': {0}",
     "error: --latency necesita cuatro umbrales en ms estrictamente crecientes (p. ej. 5,20,50,200) o 'off': {0}"),
    ("sync_needs_value",
     "error: --sync needs a value (off|checkpoint|every|sector)",
     "error: --sync necesita valor (off|checkpoint|every|sector)"),
    ("sync_invalid",
     "error: invalid value for --sync: {0} (off|checkpoint|every|sector)",
     "error: valor inválido para --sync: {0} (off|checkpoint|every|sector)"),
    ("compare_needs_value",
     "error: --compare needs a value (off|on|auto)",
     "error: --compare necesita valor (off|on|auto)"),
    ("compare_invalid",
     "error: invalid value for --compare: {0} (off|on|auto)",
     "error: valor inválido para --compare: {0} (off|on|auto)"),
    ("bulk_invalid",
     "error: --bulk accepts 128, 256, 512 or 1024 sectors (not {0}); isolation next to the problem always uses 128",
     "error: --bulk admite 128, 256, 512 o 1024 sectores (no {0}); el aislamiento junto al problema usa siempre 128"),
    ("jobs_needs_n",
     "error: --jobs requires N ≥ 1 (use 1 to force single-threaded)",
     "error: --jobs requiere N ≥ 1 (usa 1 para forzar mono-hilo)"),
    ("opt_unknown",
     "error: unknown option {0}",
     "error: opción desconocida {0}"),
    ("delay_below_t3",
     "error: --delay-ms {0} must exceed the T3 band ({1} ms); raise the delay, adjust the bands with --latency or disable the classification with --latency off",
     "error: --delay-ms {0} debe superar la banda T3 ({1} ms); sube el retardo, ajusta las bandas con --latency o desactiva la clasificación con --latency off"),
    ("open_err_named",
     "error opening {0}: {1}{2}",
     "error abriendo {0}: {1}{2}"),
    ("open_err_path_note",
     "error opening {0}: {1}{2}",
     "error abriendo {0}: {1}{2}"),
    ("open_err_path",
     "error opening {0}: {1}",
     "error abriendo {0}: {1}"),
    ("range_empty",
     "error: empty range (start={0} end={1}, total={2})",
     "error: rango vacío (start={0} end={1}, total={2})"),
    ("hpa_active",
     "HPA ACTIVE! the media answers up to {0} but exposes {1} ({2} hidden sectors)",
     "¡HPA ACTIVO! el medio atiende hasta {0} pero expone {1} ({2} sectores ocultos)"),
    ("hpa_user_native",
     "user {0} sectors / native {1} sectors",
     "user {0} sectores / nativo {1} sectores"),
    ("hpa_native_undeclared",
     "native {0} sectors (user area not declared)",
     "nativo {0} sectores (área user no declarada)"),
    ("hpa_native",
     "native {0} sectors",
     "nativo {0} sectores"),
    ("hpa_user_max_undeclared",
     "user {0} sectors / native maximum not reported",
     "user {0} sectores / máximo nativo no reportado"),
    ("ata_forensic",
     "ATA forensic (read-only): {0} · {1}{2}",
     "forense ATA (solo lectura): {0} · {1}{2}"),
    ("ata_sets",
     " · feature sets {0}",
     " · conjuntos {0}"),
    ("ata_ident",
     "direct ATA identification: model={0} firmware={1}",
     "identificación ATA directa: modelo={0} firmware={1}"),
    ("ata_capacity",
     "  capacity: {0}",
     "  capacidad: {0}"),
    ("ata_sets_list",
     "  declared feature sets: {0}",
     "  conjuntos de características declarados: {0}"),
    ("ata_acoustic",
     "  manufacturer recommended acoustic level: {0} (regrow does NOT adjust AAM/APM: that stays delegated to smartctl)",
     "  nivel acústico recomendado por el fabricante: {0} (regrow NO ajusta AAM/APM: eso lo delega a smartctl)"),
    ("smart_needs_device",
     "error: smart needs a device (--raw/--dev), not an image",
     "error: smart requiere un dispositivo (--raw/--dev), no una imagen"),
    ("smart_query_err",
     "error querying SMART of {0}: {1}",
     "error consultando SMART de {0}: {1}"),
    ("smart_no_ata",
     "and with no SMART there is no direct ATA path available to identify {0}: install smartctl or use the full disk node (not a partition).",
     "y sin SMART tampoco hay paso ATA directo disponible para identificar {0}: instale smartctl o use el nodo completo del disco (no una partición)."),
    ("selftest_needs_device",
     "error: selftest needs a device (--raw N | --dev PATH), not an image",
     "error: selftest requiere un dispositivo (--raw N | --dev PATH), no una imagen"),
    ("selftest_needs_smartctl",
     "error: selftest requires `smartctl` (smartmontools package)",
     "error: selftest requiere `smartctl` (paquete smartmontools)"),
    ("selftest_log_err",
     "error querying the self-test log: {0}{1}",
     "error consultando el registro de self-tests: {0}{1}"),
    ("selftest_aborted",
     "self-test aborted on {0}",
     "self-test abortado en {0}"),
    ("selftest_abort_rejected",
     "smartctl rejected the abort (is no test in progress?)",
     "smartctl rechazó el abort (¿no hay ninguna prueba en curso?)"),
    ("selftest_abort_err",
     "error aborting the self-test: {0}{1}",
     "error abortando el self-test: {0}{1}"),
    ("selftest_started",
     "self-test {0} started on {1}",
     "self-test {0} iniciado en {1}"),
    ("selftest_solo_note",
     "  the drive runs it on its own: don't move it or put it to sleep.",
     "  la unidad lo ejecuta sola: no la muevas ni la duermas."),
    ("selftest_progress_cmd",
     "  progress: regrow selftest status --dev {0}",
     "  progreso: regrow selftest status --dev {0}"),
    ("selftest_start_failed",
     "could not start the self-test {0}:",
     "no se pudo iniciar el self-test {0}:"),
    ("selftest_start_err",
     "error starting the self-test: {0}{1}",
     "error iniciando el self-test: {0}{1}"),
    ("sanitize_needs_mode",
     "error: sanitize asks for a mode: block-erase | block-erase-enhanced | crypto-erase | overwrite",
     "error: sanitize pide un modo: block-erase | block-erase-enhanced | crypto-erase | overwrite"),
    ("sanitize_needs_device",
     "error: sanitize requires --dev PATH or --raw N (an image is not sanitized: its file is deleted)",
     "error: sanitize requiere --dev PATH o --raw N (una imagen no se sanea: se borra el archivo)"),
    ("sanitize_mounted",
     "Blocked: {0} takes part in the mount {1}: a disk in use is never sanitized. Unmount it first.",
     "Bloqueado: {0} participa en el montaje {1}: no se sanea un disco en uso. Desmóntalo primero."),
    ("sanitize_destructive",
     "Blocked: sanitize destroys ALL content of the physical media (partition tables included). If you truly want it, add --allow-data-loss and prepare the second confirmation.",
     "Bloqueado: sanitize destruye TODO el contenido del medio físico (tablas de particiones incluidas). Si de verdad quieres hacerlo, añade --allow-data-loss y prepara la segunda confirmación."),
    ("sanitize_accepted",
     "sanitize {0} on {1}: irreversible, may take hours. --yes + --allow-data-loss accepted.",
     "sanitize {0} sobre {1}: irreversible, puede tardar horas. --yes + --allow-data-loss aceptados."),
    ("sanitize_warn",
     "You are about to sanitize {0} (mode {1}): irreversible, it erases the whole physical media and may take hours.",
     "Vas a sanear {0} (modo {1}): irreversible, borra todo el medio físico y puede tardar horas."),
    ("sanitize_word_prompt",
     "Type SANITIZE and press enter (anything else aborts):",
     "Escribe SANEAR y pulsa intro (cualquier otra cosa aborta):"),
    ("no_terminal_confirm",
     "without a terminal the typed confirmation cannot be asked: use --yes together with --allow-data-loss.",
     "sin terminal no se puede pedir la confirmación tecleada: usa --yes junto con --allow-data-loss."),
    ("sanitize_no_confirm",
     "confirmation not received: nothing was sanitized, aborted.",
     "confirmación no recibida: nada se saneó, abortado."),
    ("overwrite_needs_smartctl",
     "error: the overwrite mode requires smartctl (hdparm does not offer it).",
     "error: el modo overwrite requiere smartctl (hdparm no lo ofrece)."),
    ("no_ata_tool",
     "error: neither smartctl nor hdparm available: there is no one to delegate the ATA sanitize to.",
     "error: ni smartctl ni hdparm disponibles: no hay a quién delegar el saneado ATA."),
    ("sanitize_delegating",
     "delegating to {0} (mode {1}) on {2}… do not interrupt the process or put the drive to sleep.",
     "delegando en {0} (modo {1}) sobre {2}… no interrumpas el proceso ni duermas la unidad."),
    ("sanitize_delegated_done",
     "sanitize delegated to {0}: completed. Check the result with regrow smart --dev {1}",
     "saneado delegado a {0}: completado. Comprueba el resultado con regrow smart --dev {1}"),
    ("sanitize_exit_code",
     "{0} finished with code {1}: the sanitize did NOT complete (frozen media? it must be unlocked first — that also stays outside regrow).",
     "{0} terminó con código {1}: el saneado NO se completó (¿medio congelado? hay que desbloquearlo antes — eso también queda fuera de regrow)."),
    ("sanitize_exec_err",
     "could not run {0}: {1}{2}",
     "no se pudo ejecutar {0}: {1}{2}"),
    ("sanitize_macos",
     "on macOS sanitizing stays delegated to the media manufacturer's tool, or to diskutil secureErase 0 <disk> (one pass of random rewrite; not the native ATA mechanism). regrow does not invoke it.",
     "en macOS el saneado queda delegado a la herramienta del fabricante del medio, o a diskutil secureErase 0 <disco> (una pasada de reescritura aleatoria; no es el mecanismo nativo ATA). regrow no la invoca."),
    ("sanitize_windows",
     "on Windows ATA sanitizing stays delegated to the media manufacturer's tool; regrow does not invoke it.",
     "en Windows el saneado ATA queda delegado a la herramienta del fabricante del medio; regrow no la invoca."),
    ("sanitize_no_os",
     "this OS has no documented delegable tool for ATA sanitizing.",
     "este SO no tiene una herramienta delegable de saneado ATA documentada."),
    ("rescue_needs_source",
     "error: rescue needs a raw source (--raw N | --dev PATH); the positional path is the DESTINATION image",
     "error: rescue necesita un origen crudo (--raw N | --dev PATH); la ruta posicional es la imagen DESTINO"),
    ("rescue_needs_image",
     "error: rescue needs the destination image (positional path before the options)",
     "error: rescue necesita la imagen destino (ruta posicional antes de las opciones)"),
    ("genmap_vs_resume",
     "error: --generate-map builds the map from scratch: it does not combine with --resume (choose one).",
     "error: --generate-map construye el mapa desde cero: no combina con --resume (elige uno)."),
    ("genmap_vs_import",
     "error: --generate-map builds the map from the destination image; for a foreign map use --import-map (choose one).",
     "error: --generate-map construye el mapa desde la imagen destino; para un mapa ajeno usa --import-map (elige uno)."),
    ("genmap_needs_existing",
     "error: --generate-map needs an EXISTING destination image to deduce the map from (dd heritages). To create the image from scratch, omit the flag.",
     "error: --generate-map necesita una imagen destino EXISTENTE de la que deducir el mapa (herencias de dd). Para crear la imagen desde cero, omite el flag."),
    ("genmap_result",
     "map generated from the destination image (-G style): {0} non-zero sectors declared good (they will NOT be re-read from the source), {1} all-zero ones stay pending",
     "mapa generado desde la imagen destino (estilo -G): {0} sectores no-cero declarados buenos (NO se releerán del origen), {1} todo-cero quedan pendientes"),
    ("genmap_warning",
     "note: if a zero was legitimate data it will be re-read from the source (nothing is lost); if a non-zero was another tool's garbage it stays preserved as good — use this only with your own rescue images or reliable copies",
     "aviso: si un cero era dato legítimo se releerá del origen (nada se pierde); si un no-cero era basura de otra herramienta queda preservado como bueno — usa esto solo con imágenes de rescate propias o copias fiables"),
    ("genmap_overwrite",
     "note: a mapfile exists at {0}; --generate-map rebuilds it from the image and will overwrite it",
     "aviso: existe un mapfile en {0}; --generate-map lo reconstruye desde la imagen y lo sobrescribirá"),
    ("genmap_err",
     "error generating the map from the image: {0}",
     "error generando el mapa desde la imagen: {0}"),
    ("import_map_good",
     "foreign map imported from {0}: {1} already-good sectors will NOT be re-read",
     "mapa ajeno importado desde {0}: {1} sectores ya buenos NO se releerán"),
    ("import_map_err",
     "error importing the mapfile: {0}",
     "error importando el mapfile: {0}"),
    ("map_domain_source",
     "error: the mapfile spans {0} sectors while the source has {1}",
     "error: el mapfile es de un dominio de {0} sectores y el origen tiene {1}"),
    ("resume_from_map",
     "resuming from {0}: {1} good sectors preserved",
     "reanudando desde {0}: {1} sectores buenos preservados"),
    ("read_map_err",
     "error reading the mapfile: {0}",
     "error leyendo el mapfile: {0}"),
    ("map_ignored",
     "note: a mapfile exists at {0}; IGNORED (add --resume to continue it). It will be overwritten when the pass ends.",
     "aviso: existe un mapfile en {0}; IGNORADO (añade --resume para continuarlo). Al terminar será sobrescrito."),
    ("requeue_note",
     "requeue: {0} sectors the map had written off return to pending",
     "requeue: {0} sectores que el mapa daba por agotados vuelven a pendientes"),
    ("rescue_start",
     "{0}: {1} sectors; rescue [{2}..{3}) → {4} (mapfile {5})",
     "{0}: {1} sectores; rescate [{2}..{3}) → {4} (mapfile {5})"),
    ("backup_sector_note",
     "sector-by-sector backup: every sector of the image is saved to {0} BEFORE being overwritten",
     "respaldo sector a sector: cada sector de la imagen se guarda en {0} ANTES de sobrescribirlo"),
    ("no_backup_warn",
     "note: rescue WITHOUT sector-by-sector backup (--no-backup) — what the author asked for is to always back up",
     "aviso: rescate SIN respaldo sector a sector (--no-backup) — lo pedido por el autor es respaldar siempre"),
    ("skip_adaptive_full",
     "adaptive skip enabled: after 4 consecutive failed blocks the direct phase jumps growing distances; what is skipped is retried by the slow phases (the head stops hammering the cluster)",
     "salto adaptativo activado: tras 4 bloques fallidos seguidos la fase directa salta distancias crecientes; lo saltado lo retrabajan las fases lentas (el cabezal deja de martillar el clúster)"),
    ("rates_log_err",
     "note: I will not be able to write the rates log {0}: {1}",
     "aviso: no podré escribir el registro de tasas {0}: {1}"),
    ("rescue_progress",
     "── [{0}] sector {1} · good {2} pending {3} · blocks {4}/{5} ok-err · {6} KiB/s{7} · {8}",
     "── [{0}] sector {1} · buenos {2} pendientes {3} · bloques {4}/{5} ok-err · {6} KiB/s{7} · {8}"),
    ("slow_frag",
     " · slow {0}",
     " · lentos {0}"),
    ("rescue_err",
     "error during rescue: {0}",
     "error durante el rescate: {0}"),
    ("map_saved_resume",
     "  the map was saved at {0}; run again with --resume to continue",
     "  el mapa quedó guardado en {0}; repite con --resume para continuar"),
    ("map_exported",
     "text map exported to {0}",
     "mapa de texto exportado a {0}"),
    ("map_export_err",
     "note: could not export the text map: {0}",
     "aviso: no se pudo exportar el mapa de texto: {0}"),
    ("rescue_done",
     "rescue finished in {0}",
     "rescate terminado en {0}"),
    ("rescue_counts",
     "  good: {0}  failed (retried with --resume): {1}  scraped: {2}  unmapped: {3}",
     "  buenos: {0}  fallidos (se reintentan con --resume): {1}  rascados: {2}  sin mapear: {3}"),
    ("slow_deferred_line",
     "  slow blocks deferred by --min-read-rate in the direct phase: {0}",
     "  bloques lentos diferidos por --min-read-rate en la fase directa: {0}"),
    ("adaptive_leaps_line",
     "  adaptive leaps in the direct phase (--skip-adaptive): {0}",
     "  saltos adaptativos en la fase directa (--skip-adaptive): {0}"),
    ("rescue_pending",
     "  pending remain: repeat with --resume (identical source and destination; mapfile {0})",
     "  quedan pendientes: repite con --resume (origen y destino idénticos; mapa {0})"),
    ("clone_needs_from",
     "error: clone needs the source: --from PATH (.raw image or device node)",
     "error: clone necesita el origen: --from PATH (imagen .raw o nodo de dispositivo)"),
    ("clone_needs_dest",
     "error: clone needs the raw destination (--raw N | --dev PATH). To clone to a FILE use rescue.",
     "error: clone necesita el destino crudo (--raw N | --dev PATH). Para clonar a un ARCHIVO usa rescue."),
    ("clone_pos_path",
     "error: in clone the positional path is not the destination; the destination is given with --raw/--dev (did you mean rescue?).",
     "error: en clone la ruta posicional no es el destino; el destino se da con --raw/--dev (¿querías rescue?)."),
    ("clone_no_backup",
     "error: clone does not back up the destination's previous content (there is no sidecar on a disk): for that there is rescue.\n              If you want the backup, rescue the destination to an image first; if you accept it empty, add --no-backup.",
     "error: clone no respalda el contenido previo del destino (no hay sidecar en un disco): para eso existe rescue.\n\
             \x20 Si quieres el respaldo, rescata primero el destino a una imagen; si lo aceptas vacío, añade --no-backup."),
    ("range_empty_source",
     "error: empty range (start={0} end={1}, source={2})",
     "error: rango vacío (start={0} end={1}, origen={2})"),
    ("clone_same_disk",
     "Blocked: the source ({0}) and the destination ({1}) are the same physical disk (or the destination is a partition of the source). Cloning this way would destroy the data not yet copied.",
     "Bloqueado: el origen ({0}) y el destino ({1}) son el mismo disco físico (o el destino es una partición del origen). Clonar así destruiría los datos que aún no se copiaron."),
    ("clone_loop_device",
     "note: the destination is a loop device; clone cannot tell whether it is backed by a file. Make sure its backing file is not the source itself.",
     "aviso: el destino es un dispositivo de bucle; clone no puede saber si está respaldado por un archivo. Asegúrate de que su archivo backing no es el propio origen."),
    ("clone_dst_small",
     "error: the destination {0} has {1} sectors and the range reaches {2}; use --end {3} or less, or a larger destination.",
     "error: el destino {0} tiene {1} sectores y el rango llega a {2}; usa --end {3} o menos, o un destino mayor."),
    ("clone_overwrite",
     "Blocked: clone overwrites ALL content of the destination {0} up to sector {1}. If you truly want it, add --allow-data-loss and prepare the second confirmation.",
     "Bloqueado: clone sobrescribe TODO el contenido del destino {0} hasta el sector {1}. Si de verdad quieres hacerlo, añade --allow-data-loss y prepara la segunda confirmación."),
    ("clone_accepted",
     "clone on {0}: irreversible. --yes + --allow-data-loss accepted.",
     "clone sobre {0}: irreversible. --yes + --allow-data-loss aceptados."),
    ("clone_warn",
     "You are about to clone {0} → {1} (range [{2}..{3})): irreversible, it overwrites the destination. Type CLONE and press enter (anything else aborts):",
     "Vas a clonar {0} → {1} (rango [{2}..{3})): irreversible, sobrescribe el destino. Escribe CLONAR y pulsa intro (cualquier otra cosa aborta):"),
    ("clone_no_confirm",
     "confirmation not received: nothing was cloned, aborted.",
     "confirmación no recibida: nada se clonó, abortado."),
    ("clone_resume",
     "resuming from {0}: {1} already-cloned sectors preserved",
     "reanudando desde {0}: {1} sectores ya clonados preservados"),
    ("clone_start",
     "{0} → {1}: cloned [{2}..{3}) over {4} source sectors (destination: {5} sectors, media: {6}){7}",
     "{0} → {1}: clonado [{2}..{3}) sobre {4} sectores de origen (destino: {5} sectores, medio: {6}){7}"),
    ("clone_tail_note",
     " — the destination is smaller: {0} sectors at the end of the source stay outside",
     " — el destino es más pequeño: {0} sectores del final del origen quedan fuera"),
    ("clone_verify_note",
     "--verify in clone: every block is re-read from the destination and compared with what was written (contrast); a destination that lies aborts with the map saved",
     "--verify en clone: cada bloque se relee del destino y se compara con lo escrito (contraste); un destino que miente aborta con el mapa guardado"),
    ("clone_no_dst_backup",
     "no backup of the destination (documented): what was on {0} is lost; to keep it, rescue it to an image first",
     "sin respaldo del destino (documentado): lo que había en {0} se pierde; para conservarlo, rescátalo antes a una imagen"),
    ("skip_adaptive_short",
     "adaptive skip enabled: after 4 consecutive failed blocks the direct phase jumps growing distances; what is skipped is retried by the slow phases",
     "salto adaptativo activado: tras 4 bloques fallidos seguidos la fase directa salta distancias crecientes; lo saltado lo retrabajan las fases lentas"),
    ("clone_err",
     "error during cloning: {0}",
     "error durante el clonado: {0}"),
    ("clone_map_saved",
     "  the map was saved at {0}; run again with --resume to continue (same source and destination)",
     "  el mapa quedó guardado en {0}; repite con --resume para continuar (mismos origen y destino)"),
    ("clone_done",
     "clone finished in {0}",
     "clonado terminado en {0}"),
    ("clone_counts",
     "  cloned: {0}  unreadable in the source (left un-copied): {1}  scraped: {2}  not retried yet: {3}",
     "  clonados: {0}  ilegibles en el origen (quedan sin copiar): {1}  rascados: {2}  sin reintentar aún: {3}"),
    ("clone_pending",
     "  pending remain: repeat with --resume (mapfile {0}). A source with unreadables CANNOT be cloned byte for byte: compare the result only on the good sectors of the map.",
     "  quedan pendientes: repite con --resume (mapa {0}). Un origen con ilegibles NO puede clonarse byte a byte: compara el resultado solo en los sectores buenos del mapa."),
    ("fill_needs_image",
     "error: the fill mode needs the destination image (positional path before the options)",
     "error: el modo relleno necesita la imagen destino (ruta posicional antes de las opciones)"),
    ("fill_not_multiple",
     "error: the image {0} is {1} bytes, which is not a multiple of 512",
     "error: la imagen {0} tiene {1} bytes, que no es múltiplo de 512"),
    ("fill_no_image",
     "error: the destination image does not exist; give --sectors N to create it sparse before the fill",
     "error: la imagen destino no existe; indica --sectors N para crearla sparse antes del relleno"),
    ("fill_donor_open",
     "error: cannot open the donor {0}: {1}",
     "error: no se puede abrir el donante {0}: {1}"),
    ("fill_import",
     "foreign map imported from {0}: {1} good · {2} pending",
     "mapa ajeno importado desde {0}: {1} buenos · {2} pendientes"),
    ("map_domain_image",
     "error: the mapfile spans {0} sectors while the image has {1}",
     "error: el mapfile es de un dominio de {0} sectores y la imagen tiene {1}"),
    ("fill_using_map",
     "using the mapfile {0}: {1} good preserved · {2} pending",
     "usando el mapfile {0}: {1} buenos preservados · {2} pendientes"),
    ("donor_map_note",
     "donor map {0}: {1} certifiable sectors",
     "mapa del donante {0}: {1} sectores certificables"),
    ("donor_map_err",
     "error reading the donor's mapfile: {0}",
     "error leyendo el mapfile del donante: {0}"),
    ("range_empty_total",
     "error: empty range (start={0} end={1}, total={2})",
     "error: rango vacío (start={0} end={1}, total={2})"),
    ("fill_start",
     "fill: {0} ({1} sectors) ← donor {2} ({3} sectors) · window [{4}..{5}) · mapfile {6}",
     "relleno: {0} ({1} sectores) ← donante {2} ({3} sectores) · ventana [{4}..{5}) · mapa {6}"),
    ("donor_short",
     "note: the donor reaches sector {0}; the pendings beyond it cannot be filled from it",
     "aviso: el donante llega hasta el sector {0}; los pendientes más allá no podrán rellenarse desde él"),
    ("donor_no_map",
     "no donor map: its all-zero sectors are filtered out (a hole and a zero are indistinguishable in a file); use --donor-map to certify, or --allow-zeros to write them anyway",
     "sin mapa del donante: se filtran sus sectores todo-cero (un hueco y un cero son indistinguibles en un archivo); usa --donor-map para certificar, o --allow-zeros para escribirlos igualmente"),
    ("fill_backup",
     "sector-by-sector backup before writing: {0}",
     "respaldo sector a sector antes de escribir: {0}"),
    ("fill_no_backup",
     "note: fill WITHOUT sector-by-sector backup (--no-backup) — what the author asked for is to always back up",
     "aviso: relleno SIN respaldo sector a sector (--no-backup) — lo pedido por el autor es respaldar siempre"),
    ("fill_progress",
     "── [fill] sector {0} · filled {1} · zeros skipped {2} · no donor {3} · pending {4} · {5}",
     "── [relleno] sector {0} · llenados {1} · ceros omitidos {2} · sin donante {3} · pendientes {4} · {5}"),
    ("fill_err",
     "error during the fill: {0}",
     "error durante el relleno: {0}"),
    ("fill_map_saved",
     "  the map was saved at {0}",
     "  el mapa quedó guardado en {0}"),
    ("fill_done",
     "fill finished in {0}",
     "relleno terminado en {0}"),
    ("fill_counts",
     "  filled from the donor: {0}  zeros skipped: {1}  no data in the donor: {2}  failed donor reads: {3}",
     "  llenados desde el donante: {0}  ceros omitidos: {1}  sin dato en el donante: {2}  lecturas fallidas del donante: {3}"),
    ("fill_image_now",
     "  image now: {0} good · {1} pending",
     "  imagen ahora: {0} buenos · {1} pendientes"),
    ("import_needs_sectors",
     "error: --import-map needs --sectors N (the mapfile's sector domain)",
     "error: --import-map necesita --sectors N (dominio de sectores del mapfile)"),
    ("write_err",
     "cannot write {0}: {1}",
     "no se puede escribir {0}: {1}"),
    ("rescue_state_written",
     "rescue state written to {0} (open it in the browser)",
     "estado del rescate escrito en {0} (ábrelo en el navegador)"),
    ("no_sectors_no_checkpoint",
     "error: --sectors N is missing and there is no checkpoint DISK{0}.state to take the range from",
     "error: falta --sectors N y no hay checkpoint DISK{0}.state del que tomar el rango"),
    ("checkpoint_read_err",
     "error reading the checkpoint: {0}",
     "error leyendo el checkpoint: {0}"),
    ("surfmap_written",
     "surface map written to {0} (open it in the browser)",
     "mapa de superficie escrito en {0} (ábrelo en el navegador)"),
    ("smart_rotation_frag",
     " · SMART rotation: {0}",
     " · rotación SMART: {0}"),
    ("prescan_head",
     "{0}: {1} sectors (media: {2}), bulk sweep [{3}..{4}) — prescan{5}",
     "{0}: {1} sectores (medio: {2}), barrido bulk [{3}..{4}) — prescan{5}"),
    ("time_elapsed",
     "Time elapsed: {0}",
     "Tiempo transcurrido: {0}"),
    ("bulk_isolation_counts",
     "{0} clean bulk blocks, {1} blocks required isolation",
     "{0} bloques bulk limpios, {1} bloques requirieron aislamiento"),
    ("illegible_slow_counts",
     "{0} unreadable sectors, {1} slow sectors",
     "{0} sectores ilegibles, {1} sectores lentos"),
    ("bands_line",
     "bands: T1 {0}  T2 {1}  T3 {2}  T4 {3}",
     "bandas: T1 {0}  T2 {1}  T3 {2}  T4 {3}"),
    ("slow_band_t",
     "slow band T{0}",
     "lento banda T{0}"),
    ("more_problematic",
     "  … ({0} more problematic ones; the log stays detailed)",
     "  … ({0} problemáticos más; el log queda detallado)"),
    ("seek_head",
     "{0}: {1} sectors (media: {2}), positioning probe [{3}..{4}) — speedtest --seek ({5} random reads){6}",
     "{0}: {1} sectores (medio: {2}), sondeo de posicionamiento [{3}..{4}) — speedtest --seek ({5} lecturas aleatorias){6}"),
    ("seek_solid_note",
     "note: on solid media these figures are access time, not mechanical seek",
     "aviso: en medio sólido estas cifras son tiempo de acceso, no seek mecánico"),
    ("seek_verify_note",
     "note: in seek mode --verify is ignored (here what matters is the real read's time)",
     "aviso: en modo seek se ignora --verify (aquí interesa el tiempo de la lectura real)"),
    ("seek_stats",
     "mean: {0} ms · median: {1} ms · p95: {2} ms · maximum: {3} ms over {4} probes ({5} s), {6} failed reads",
     "media: {0} ms · mediana: {1} ms · p95: {2} ms · máximo: {3} ms en {4} sondeos ({5} s), {6} lecturas fallidas"),
    ("slow_probes",
     "slowest probes:",
     "sondeos más lentos:"),
    ("bulk_head",
     "{0}: {1} sectors (media: {2}), bulk read [{3}..{4}) — speedtest ({5} KiB/block){6}",
     "{0}: {1} sectores (medio: {2}), lectura bulk [{3}..{4}) — speedtest ({5} KiB/bloque){6}"),
    ("bulk_stats",
     "mean: {0} MB/s over {1} blocks ({2} sectors), {3} blocks with error",
     "media: {0} MB/s en {1} bloques ({2} sectores), {3} bloques con error"),
    ("slow_zones",
     "slowest zones:",
     "zonas más lentas:"),
    ("tramos_pendentes",
     "{0} pending ranges",
     "{0} tramos pendientes"),
    ("result_map_domain",
     "error: the result map {0} declares {1} sectors while the unit has {2}",
     "error: el mapa de resultados {0} declara {1} sectores y la unidad tiene {2}"),
    ("surgical_resume_read_err",
     "error: the surgical pass resumes annotating in {0}, but it cannot be read: {1}",
     "error: la pasada quirúrgica reanuda anotando en {0}, pero no se puede leer: {1}"),
    ("surgical_resume",
     "resuming the surgical pass ({0}): {1} ({2} sectors) according to {3}",
     "reanudando la pasada quirúrgica ({0}): {1} ({2} sectores) según {3}"),
    ("plan_of_other_unit",
     "error: {0} is the plan of a {1} pass of unit {2}; delete it to start clean",
     "error: {0} es el plan de una pasada {1} de la unidad {2}; bórralo para empezar limpia"),
    ("plan_read_err",
     "error reading the ranges plan {0}: {1}",
     "error leyendo el plan de tramos {0}: {1}"),
    ("import_map_err_path",
     "error importing the mapfile {0}: {1}",
     "error importando el mapfile {0}: {1}"),
    ("map_above_domain",
     "error: the mapfile reaches sector {0}, above the {1} sectors (≈2 TiB) that this version handles",
     "error: el mapfile llega al sector {0}, por encima de los {1} sectores (≈2 TiB) que esta versión maneja"),
    ("import_no_touch",
     "foreign map imported from {0}: {1} good sectors are neither read nor written",
     "mapa ajeno importado desde {0}: {1} sectores buenos NO se leen ni se escriben"),
    ("sectores_window",
     "sectors {0}..{1}",
     "sectores {0}..{1}"),
    ("bisturi_note",
     "surgery: {0} ({1} sectors, {2} GB; {3} sectors already scraped by others) — window: {4}",
     "bisturí: {0} ({1} sectores, {2} GB; {3} sectores ya rascados por otros) — ventana: {4}"),
    ("plan_save_err",
     "error saving the ranges plan {0}: {1}",
     "error guardando el plan de tramos {0}: {1}"),
    ("no_checkpoint_zero",
     "there is no checkpoint at {0}; the pass starts from scratch",
     "no hay checkpoint en {0}; la pasada empieza de cero"),
    ("checkpoint_read_err_bare",
     "error reading checkpoint: {0}",
     "error leyendo checkpoint: {0}"),
    ("checkpoint_other_mode",
     "error: the pending checkpoint belongs to a {0} pass ({1}); resume it with that mode or delete {2}",
     "error: el checkpoint pendiente es de una pasada {0} ({1}); reanúdala con ese modo o borra {2}"),
    ("resume_completed",
     "resuming {0}: {1} sectors already completed, continuing at {2}..{3}",
     "reanudando {0}: {1} sectores ya completados, continuación en {2}..{3}"),
    ("checkpoint_exhausted",
     "error: the checkpoint no longer leaves pending sectors on this disk ({0}); delete {1} to start from scratch",
     "error: el checkpoint ya no deja sectores pendientes en este disco ({0}); borra {1} para empezar de cero"),
    ("window_nothing",
     "no pending range remains in the window: nothing to do",
     "no queda ningún tramo pendiente en la ventana: nada que hacer"),
    ("version_note",
     "ReGrow {0} — © 2026 TuckerDS · free software under the GPL-3.0-or-later license (no guarantee of use; see LICENSE)",
     "ReGrow {0} — © 2026 TuckerDS · software libre bajo licencia GPL-3.0-or-later (sin garantía de uso; ver LICENSE)"),
    ("wear_attr",
     "used={0} %  mediaErrors={1}  wearLeveling={2}",
     "usado={0} %  mediaErrors={1}  wearLeveling={2}"),
    ("panel_remaining",
     "| {0}%  remaining {1}",
     "| {0}%  restante {1}"),
    ("danados_detectados",
     "{0} damaged sectors detected",
     "{0} sectores dañados detectados"),
    ("retardos_bands",
     "{0} delays  T1 {1}  T2 {2}  T3 {3}",
     "{0} retardos  T1 {1}  T2 {2}  T3 {3}"),
    ("retardos_detectados",
     "{0} delays detected",
     "{0} retardos detectados"),
    ("battery_split",
     "{0} passed the battery · {1} marginal · {2} bad write path",
     "{0} superaron la battery · {1} marginales · {2} escritura mala"),
    ("danados_recuperados",
     "{0} damaged sectors recovered",
     "{0} sectores dañados recuperados"),
    ("ya_buenas_frag",
     " · already-good {0}",
     " · ya-buenas {0}"),
    ("descargas_frag",
     " · flushes {0} ({1} ms)",
     " · descargas {0} ({1} ms)"),
    ("sectores_inspeccionados",
     "{0} sectors inspected",
     "{0} sectores inspeccionados"),
    ("read_file_err",
     "note: could not read {0}: {1}",
     "aviso: no se pudo leer {0}: {1}"),
    ("records_recovered",
     "note: {0} records recovered from a previous hard cut ({1})",
     "aviso: {0} records recuperados de un corte duro previo ({1})"),
    ("log_rotate_err",
     "error rotating the log chain: {0}",
     "error rotando cadena de logs: {0}"),
    ("log_write_err",
     "error writing {0}: {1}",
     "error escribiendo {0}: {1}"),
    ("retire_err",
     "note: could not retire {0}: {1}",
     "aviso: no se pudo retirar {0}: {1}"),
    ("disklist_err",
     "error updating disklist.cfg: {0}",
     "error actualizando disklist.cfg: {0}"),
    ("log_written",
     "log written: {0}",
     "log escrito: {0}"),
    ("jobs_clamped",
     "note: --jobs {0} clamped to {1} (the threads ceiling belongs to the engine)",
     "aviso: --jobs {0} recortado a {1} (el techo de hebras es del motor)"),
    ("surgical_pending_cli",
     "error: there is a {0} surgical pass pending ({1} sectors in {2}, plan at {3}). Resume it through the CLI with --resume, or delete that plan and the checkpoint to sweep the continuous range.",
     "error: hay una pasada quirúrgica {0} pendiente ({1} sectores en {2}, plan en {3}). Reanúdala por CLI con --resume, o borra ese plan y el checkpoint para barrer el rango continuo."),
    ("pass_head",
     "{0}: {1} sectors (media: {2}), range [{3}..{4}) — {5} mode{6}",
     "{0}: {1} sectores (medio: {2}), rango [{3}..{4}) — modo {5}{6}"),
    ("surgical_note",
     "surgical pass: {0} ({1} sectors); from the rest of the range not a single sector is read or written",
     "pasada quirúrgica: {0} ({1} sectores); del resto del rango no se lee ni se escribe ni un sector"),
    ("phys_block_note",
     "physical blocks of {0} B (4Kn): aligned block access; writes preserve the neighboring sectors (read-modify-write)",
     "bloques físicos de {0} B (4Kn): acceso por bloque alineado; las escrituras preservan los sectores vecinos (lectura-modificación-escritura)"),
    ("ssd_wear_warn",
     "note: regenerating on an SSD wears the NAND (--ssd-wear-ok accepted). Current cost: {0}",
     "aviso: regenerar sobre SSD desgasta la NAND (--ssd-wear-ok aceptado). Coste actual: {0}"),
    ("battery_mounted",
     "Blocked: {0} takes part in the mount {1}; the battery would rewrite sectors while the filesystem uses them. Unmount it first or work on an image.",
     "Bloqueado: {0} participa en el montaje {1}; la battery reescribiría sectores mientras el sistema de archivos los usa. Desmóntalo primero o trabaja sobre una imagen."),
    ("backup_open_err",
     "error opening the backup at {0}: {1}",
     "error abriendo el respaldo en {0}: {1}"),
    ("maxtemp_no_smartctl",
     "note: --max-temp {0} °C requested, but `smartctl` is not installed; the temperature control stays inactive",
     "aviso: --max-temp {0} °C solicitado, pero `smartctl` no está instalado; el control de temperatura queda inactivo"),
    ("maxtemp_image",
     "note: --max-temp ignored (SMART not available for a file image; threshold {0} °C)",
     "aviso: --max-temp ignorado (SMART no disponible para una imagen de archivo; umbral {0} °C)"),
    ("checkpoint_save_err",
     "note: could not save the checkpoint: {0}",
     "aviso: no se pudo guardar el checkpoint: {0}"),
    ("descargas_yabuenas_frag",
     " · flushes {0} · already-good {1}",
     " · descargas {0} · ya-buenas {1}"),
    ("live_line",
     "── sector {0} ({1} %) · T{2} U{3} V{4} X{5} · unreadable {6}{7}{8} · {9} MB · elapsed {10} · ETA ~{11}",
     "── sector {0} ({1} %) · T{2} U{3} V{4} X{5} · ilegibles {6}{7}{8} · {9} MB · transcurrido {10} · ETA ~{11}"),
    ("queue_dump_err",
     "note: could not dump the records queue {0}: {1}",
     "aviso: no se pudo volcar la cola de registros {0}: {1}"),
    ("parallel_note",
     "parallel scan: {0} threads over contiguous ranges aligned to the bulk block — the checkpoint advances only through the common prefix",
     "escaneo paralelo: {0} hebras sobre tramos contiguos alineados al bloque bulk — el checkpoint avanza solo por el prefijo común"),
    ("result_map_note",
     "result map: {0} sectors repaired and verified, {1} remain pending → {2}",
     "mapa de resultados: {0} sectores reparados y verificados, {1} siguen pendientes → {2}"),
    ("result_map_save_err",
     "note: could not save the result map {0}: {1}",
     "aviso: no se pudo guardar el mapa de resultados {0}: {1}"),
    ("battery_full",
     "{0} sectors passed the whole battery (4 patterns + verified restoration)",
     "{0} sectores superaron la battery entera (4 patrones + restauración verificada)"),
    ("marginal_warn",
     "note: {0} MARGINAL sectors (M): they write and restore well, but they fail on some pattern — healthy today, suspicious tomorrow",
     "aviso: {0} sectores MARGINALES (M): escriben y restauran bien, pero fallan con algún patrón — sanos hoy, sospechosos mañana"),
    ("badwrite_warn",
     "{0} sectors with a bad WRITE PATH (W)",
     "{0} sectores con RUTA DE ESCRITURA mala (W)"),
    ("bands_slow_line",
     "Slow by band: T1(>{0} ms) {1}  T2(>{2} ms) {3}  T3(>{4} ms) {5}",
     "Lentos por banda: T1(>{0} ms) {1}  T2(>{2} ms) {3}  T3(>{4} ms) {5}"),
    ("skipped_good",
     "{0} healthy sectors skipped (prescan or foreign map)",
     "{0} sectores sanos salteados (prescan o mapa ajeno)"),
    ("already_good_units",
     "{0} units already good (identical destination: the physical write was skipped)",
     "{0} unidades ya buenas (destino idéntico: se omitió la escritura física)"),
    ("durability_note",
     "durability: {0} flushes ({1} ms of measured cost)",
     "durabilidad: {0} descargas ({1} ms de coste medido)"),
    ("backed_up_note",
     "{0} sectors backed up before rewriting",
     "{0} sectores respaldados antes de reescribir"),
    ("zeros_written_warn",
     "note: {0} unreadable sectors rewritten with zeros (destructive, --allow-data-loss)",
     "aviso: {0} sectores ilegibles reescritos con ceros (destructivo, --allow-data-loss)"),
    ("smart_end",
     "SMART at the end: {0}",
     "SMART al final: {0}"),
    ("forced_writes_frag",
     " · forced writes with flush: {0}",
     " · escrituras forzosas con descarga: {0}"),
    ("smart_during",
     "SMART during the pass: {0}{1}",
     "SMART durante la pasada: {0}{1}"),
    ("pass_aborted",
     "PASS ABORTED at sector {0}. Checkpoint saved: {1} — resume with --resume or by choosing this unit in the menu.",
     "PASE ABORTADO en sector {0}. Guardado checkpoint: {1} — reanuda con --resume o eligiendo esta unidad en el menú."),
    ("ranges_saved",
     "the pending ranges stayed at {0}: --resume takes them back without giving the mapfile again",
     "los tramos pendientes quedaron en {0}: --resume los retoma sin volver a dar el mapfile"),
    ("perm_root",
     " (root/administrator required)",
     " (se requiere root/administrador)"),
    ("mode_scan",
     "SCAN",
     "ESCANEO"),
    ("mode_repair",
     "REPAIR",
     "REPARACIÓN"),
    ("mode_refresh",
     "REFRESH",
     "REFRESCO"),
    ("mode_regenerate",
     "REGENERATE",
     "REGENERACIÓN"),
    ("mode_testwrite",
     "MULTI-PATTERN BATTERY",
     "BATTERY MULTI-PATRÓN"),
    ("tramos_1",
     "1 pending range",
     "1 tramo pendiente"),
    ("ata_unknown",
     "unknown",
     "desconocido"),    ("lat_missing_value",
     "(missing value)",
     "(falta el valor)"),
    ("needs_image_or_raw",
     "error: the image or --raw/--dev is missing",
     "error: falta la imagen o --raw/--dev"),
    ("no_scan_target",
     "no scan target",
     "sin objetivo que escanear"),
    ("hpa_none",
     "capacities not reported",
     "capacidades no reportadas"),
    ("ata_note_readonly",
     "  regrow does not modify HPA/DCO or the configuration overlay: pure read-only forensics",
     "  regrow no modifica HPA/DCO ni el configuration overlay: forense puro de lectura"),
    ("verify_direct_frag",
     " — direct firmware verification (without transferring content)",
     " — verificación directa del firmware (sin transferir contenido)"),
    ("verify_degrade_frag",
     " — the media does not expose direct verification: degrades to normal reads",
     " — el medio no expone verificación directa: degrada a lecturas normales"),
    ("probe_progress",
     "probed {0} sectors",
     "sondeados {0} sectores"),
    ("read_progress",
     "read {0} sectors",
     "leídos {0} sectores"),
    ("whole_disk",
     "whole disk",
     "todo el disco"),
    ("jobs_mono_note",
     "note: --jobs only governs continuous scanning; this pass is single-threaded",
     "aviso: --jobs solo rige el escaneo continuo; esta pasada es mono-hilo"),
    ("gate_ssd_block",
     "Blocked: the media is solid (SSD/NVMe). Regenerating healthy pages consumes P/E cycles across the whole NAND (irreversible wear, no magnetic benefit). If you still want to continue, add --ssd-wear-ok.",
     "Bloqueado: el medio es sólido (SSD/NVMe). Regenerar páginas sanas consume ciclos P/E de toda la NAND (desgaste irreversible, sin beneficio magnético). Si aun así quieres continuar, añade --ssd-wear-ok."),
    ("gate_ssd_warn",
     "note: regenerating on an SSD wears the NAND with no benefit (--ssd-wear-ok accepted)",
     "aviso: regenerar sobre SSD desgasta la NAND sin beneficio (--ssd-wear-ok aceptado)"),
    ("gate_media_warn",
     "note: the media type could not be confirmed; if it were solid, regenerating would wear the NAND with no benefit",
     "aviso: no se pudo confirmar el tipo de medio; si fuera sólido, regenerar desgastaría la NAND sin beneficio"),
    ("battery_block_surg",
     "Blocked: the surgical battery writes adversarial patterns over the pending ranges, which often hold rescuable data. Give --backup DIR (a sidecar that allows restoring) or --allow-data-loss if you accept the loss.",
     "Bloqueado: la battery quirúrgica escribe patrones adversarios sobre los tramos pendientes, que suelen contener dato rescatable. Da --backup DIR (sidecar que permite restaurar) o --allow-data-loss si aceptas la pérdida."),
    ("battery_block_full",
     "Blocked: the full-range battery writes adversarial patterns over healthy sectors too. Give --backup DIR (a sidecar that allows restoring) or --allow-data-loss if you accept the loss; or use --import-map for the surgical version.",
     "Bloqueado: la battery en rango completo escribe patrones adversarios también sobre sectores sanos. Da --backup DIR (sidecar que permite restaurar) o --allow-data-loss si aceptas la pérdida; o usa --import-map para la versión quirúrgica."),
    ("battery_gate_block",
     "Blocked: the media is solid (SSD/NVMe); a full-range battery would spend P/E cycles across the whole NAND with no magnetic benefit. --ssd-wear-ok to continue with a warning.",
     "Bloqueado: el medio es sólido (SSD/NVMe); una battery de rango completo gastaría ciclos P/E de toda la NAND sin beneficio magnético. --ssd-wear-ok para continuar con aviso."),
    ("battery_gate_warn",
     "note: battery on solid media: every pattern written consumes P/E cycles",
     "aviso: battery sobre medio sólido: cada patrón escrito consume ciclos P/E"),
    ("battery_gate_media_warn",
     "note: the media type could not be confirmed; if it were solid, the battery would spend P/E cycles of the NAND",
     "aviso: no se pudo confirmar el tipo de medio; si fuera sólido, la battery gastaría ciclos P/E de la NAND"),
    ("battery_surg_warn",
     "note: the surgical battery spends P/E cycles on this solid media's pending sectors",
     "aviso: la battery quirúrgica gasta ciclos P/E en los sectores pendientes de este medio sólido"),
    ("regen_running",
     "Regenerating…",
     "Regenerando…"),
    ("esc_hint",
     "ESC pauses or aborts the pass",
     "ESC pausa o aborta el pase"),
    ("compare_skip_note",
     "note: in repair, writing is the goal — the prior comparison skipped writes the firmware should have received (not rewriting a pending sector does NOT force its remapping)",
     "aviso: en repair, escribir es el objetivo — la comparación previa saltó escrituras que el firmware debía recibir (no reescribir un sector pendiente NO fuerza su remapeo)"),    ("rescue_image_size",
     "the existing image is {0} bytes and {1} are required (an image of another size is not touched: use another path or delete it deliberately)",
     "la imagen existente tiene {0} bytes y se requieren {1} (no se toca una imagen de otro tamaño: usa otra ruta o bórra a conciencia)"),
    ("rescue_write_mismatch",
     "the destination did not return what was written to it (sectors {0}..{1})",
     "el destino no devolvió lo que se le escribió (sectores {0}..{1})"),
    ("rescue_cooling",
     "note: {0} °C (threshold {1} °C) — cooling before continuing…",
     "aviso: {0} °C (umbral {1} °C) — enfriando antes de seguir…"),
    ("rescue_still_hot",
     "the disk is still at {0} °C after 10 min — rescue stopped (mapfile saved)",
     "el disco sigue a {0} °C tras 10 min — rescate detenido (mapfile guardado)"),
    ("rescue_temp_recovered",
     "temperature recovered: {0} °C — resuming",
     "temperatura recuperada: {0} °C — reanudando"),
    ("rescue_slow_block",
     "note: block of {0} sectors at {1} read in {2} ms (threshold {3} ms): deferred to the slow phases",
     "aviso: bloque de {0} sectores en {1} leído en {2} ms (umbral {3} ms): diferido a las fases lentas"),
    ("rescue_adaptive_leap",
     "adaptive leap: {0} pending sectors are left for the slow phases (the head stops hammering the cluster)",
     "salto adaptativo: {0} sectores pendientes se dejan para las fases lentas (el cabezal deja de martillar el clúster)"),
    ("rescue_scrape_start",
     "scrape: {0} pending sectors tried one by one ({1} attempt{2} each)",
     "rascado: {0} sectores pendientes se intentan uno a uno ({1} tentativa{2} cada uno)"),
    ("fill_donor_unreadable",
     "note: donor unreadable at sector {0}: {1}",
     "aviso: donante ilegible en sector {0}: {1}"),
    ("smart_delta_summary",
     "reallocated={0} pending={1} uncorrectable={2} crc={3}",
     "reasignados={0} pendientes={1} noCorregibles={2} crc={3}"),
    ("smart_unavailable",
     "{0}: SMART not available (install smartmontools/smartctl)",
     "{0}: SMART no disponible (instala smartmontools/smartctl)"),
    ("smart_header",
     "{0}: SMART {1}",
     "{0}: SMART {1}"),
    ("smart_model",
     "  model: {0}",
     "  modelo: {0}"),
    ("smart_realloc",
     "  reallocated sectors: {0}",
     "  sectores reasignados: {0}"),
    ("smart_pending",
     "  sectors pending reallocation: {0}",
     "  sectores pendientes de reasignación: {0}"),
    ("smart_uncorrectable",
     "  uncorrectable sectors: {0}",
     "  sectores no corregibles: {0}"),
    ("smart_crc",
     "  transport CRC errors: {0}",
     "  errores CRC de transporte: {0}"),
    ("smart_temp",
     "  temperature: {0}",
     "  temperatura: {0}"),
    ("smart_rotation",
     "  rotation: {0}",
     "  rotación: {0}"),
    ("smart_wear",
     "  wear: used={0} %  mediaErrors={1}  wearLeveling={2}",
     "  desgaste: usado={0} %  mediaErrors={1}  wearLeveling={2}"),
    ("smart_delta_item",
     "{0} {1}→{2} ({3}{4})",
     "{0} {1}→{2} ({3}{4})"),
    ("temp_pause",
     "\\nnote: {0} °C (threshold {1} °C) — pausing until it cools… [{2}]",
     "\\naviso: {0} °C (umbral {1} °C) — pausando hasta enfriar… [{2}]"),
    ("temp_recovered",
     "temperature recovered: {0} °C — resuming",
     "recuperada temperatura: {0} °C — reanudando"),
    ("temp_abort",
     "\\naborting: temperature above {0} °C for more than {1} min",
     "\\nabortando: temperatura por encima de {0} °C durante más de {1} min"),
    ("selftest_none",
     "{0}: no self-tests recorded (start one with `regrow selftest short|long`)",
     "{0}: sin self-tests registrados (arranca uno con `regrow selftest short|long`)"),
    ("selftest_log_header",
     "{0}: self-test log (most recent first)",
     "{0}: registro de self-tests (más reciente primero)"),
    ("selftest_remaining",
     " {0}% remaining",
     " {0}% restante"),
    ("selftest_first_err",
     "  first error at sector {0}",
     "  primer error en sector {0}"),
    ("selftest_row",
     "  #{0}  {1} — {2}{3}  (life hours: {4}){5}",
     "  #{0}  {1} — {2}{3}  (horas de vida: {4}){5}"),
    ("selftest_reading",
     "  reading: {0}",
     "  lectura: {0}"),
    ("st_missing_field",
     "missing field: {0}",
     "campo ausente: {0}"),
    ("resume_note",
     "{0} interrupted: {1} sectors completed, resume at sector {2} (range {3}..{4})",
     "{0} interrumpida: {1} sectores completados, reanuda en el sector {2} (rango {3}..{4})"),
    ("rescue_rate_abort",
     "maximum error rate exceeded — rescue stopped with the mapfile saved (raise --max-error-rate or omit it to keep insisting)",
     "tasa máxima de errores superada — rescate detenido con el mapfile guardado (sube --max-error-rate u omítelo para seguir insistiendo)"),
    ("rescue_interrupted",
     "rescue interrupted — mapfile saved",
     "rescate interrumpido — mapfile guardado"),
    ("fill_interrupted",
     "fill interrupted — mapfile saved",
     "relleno interrumpido — mapfile guardado"),
    ("st_bad_checkpoint",
     "malformed checkpoint",
     "checkpoint mal formado"),
    ("st_bad_mode",
     "invalid mode",
     "modo inválido"),
    ("st_ranges_bad",
     "malformed ranges plan",
     "plan de tramos mal formado"),
    ("st_ranges_corrupt",
     "the ranges plan is corrupt (empty, overlapping or out of order)",
     "plan de tramos corrupto (vacíos, solapados o desordenados)"),
    ("log_err_line_long",
     "record line too long",
     "línea de registro demasiado larga"),
    ("log_err_sector",
     "non-numeric sector",
     "sector no numérico"),
    ("log_err_flag",
     "unknown flag",
     "flag desconocido"),
    ("log_err_run",
     "non-numeric run-length",
     "run-length no numérico"),
    ("log_err_missing_run",
     "missing run-length",
     "run-length ausente"),
    ("smart_on",
     "enabled",
     "habilitado"),
    ("smart_off",
     "disabled",
     "deshabilitado"),
    ("smart_no_change",
     "no change",
     "sin cambios"),
    ("dl_realloc",
     "reallocated",
     "reasignados"),
    ("dl_pending",
     "pending",
     "pendientes"),
    ("dl_uncorrectable",
     "uncorrectable",
     "noCorregibles"),
    ("dl_crc",
     "crc",
     "crc"),
    ("dl_used",
     "used%",
     "usado%"),
    ("dl_media_errors",
     "mediaErrors",
     "mediaErrors"),
    ("dl_wear",
     "wear",
     "wear"),
    ("selftest_ok",
     "the last test finished without errors",
     "la última prueba terminó sin errores"),
    ("selftest_in_progress",
     "a test is in progress",
     "hay una prueba en curso"),
    ("selftest_aborted_note",
     "the last test was aborted",
     "la última prueba fue interrumpida"),
    ("selftest_failed_note",
     "the last test detected failures",
     "la última prueba detectó fallos"),    ("phase_direct",
     "direct",
     "directa"),
    ("phase_split",
     "split",
     "división"),
    ("phase_scrape",
     "scrape",
     "rascado"),
    ("phase_reverse",
     "reverse",
     "inversa"),
    ("media_hdd",
     "mechanical HDD",
     "HDD mecánico"),
    ("media_ssd",
     "solid SSD/NVMe",
     "SSD/NVMe sólido"),
    ("media_unknown",
     "unknown media",
     "medio desconocido"),
    ("maps_dom",
     "domain: {0} sectors = {1} · {2} ranges",
     "dominio: {0} sectores = {1} · {2} rangos"),
    ("maps_st_good",
     "  + finished   : {0} ({1} %)",
     "  + terminados : {0} ({1} %)"),
    ("maps_st_pending",
     "  - pending    : {0} (explicit {1} + unmapped gaps {2})",
     "  - pendientes : {0} (explícitos {1} + huecos sin mapear {2})"),
    ("maps_st_scraped",
     "  ? exhausted  : {0} ({1} %)",
     "  ? agotados   : {0} ({1} %)"),
    ("maps_st_damage",
     "  damage areas : {0} (pending {1} · exhausted {2})",
     "  áreas de daño: {0} (pendientes {1} · agotadas {2})"),
    ("maps_merge_dom_diff",
     "different domains ({0} vs {1}): use `shift` before merging",
     "dominios distintos ({0} vs {1}): usa `shift` antes de fusionar"),
    ("maps_diff_dom_diff",
     "different domains ({0} vs {1}): use `shift` before comparing",
     "dominios distintos ({0} vs {1}): usa `shift` antes de comparar"),
    ("ann_h1",
     "# Mapfile annotated by regrow — {0} (read-only copy; the master is not touched)\n",
     "# Mapfile anotado por regrow — {0} (copia de lectura; el maestro no se toca)\n"),
    ("ann_h2",
     "# Domain: {0} sectors = {1} · {2} ranges\n",
     "# Dominio: {0} sectores = {1} · {2} rangos\n"),
    ("ann_h3",
     "#   + finished: {0} ({1} %) · - pending: {2} · ? exhausted: {3} ({4} %)\n",
     "#   + terminados: {0} ({1} %) · - pendientes: {2} · ? agotados: {3} ({4} %)\n"),
    ("ann_h4",
     "#   damage areas: {0} (pending {1} · exhausted {2}){3}\n",
     "#   áreas de daño: {0} (pendientes {1} · agotadas {2}){3}\n"),
    ("ann_row",
     "0x{0}  0x{1}  {2}   # {3} · {4} ({5} %)",
     "0x{0}  0x{1}  {2}   # {3} · {4} ({5} %)"),
    ("ann_area",
     " · area {0}",
     " · área {0}"),
    ("ann_retries",
     " · retries {0}",
     " · reintentos {0}"),
    ("maps_list_bad",
     "invalid entry in the list: '{0}' (blocks or 'start-end' ranges expected)",
     "entrada inválida en la lista: '{0}' (se esperan bloques o rangos 'inicio-fin')"),
    ("maps_bitmap_dom_small",
     "the bitmap covers {0} sectors but the declared domain is {1}",
     "el bitmap cubre {0} sectores pero el dominio declarado es {1}"),
    ("maps_done_ok",
     "rescue finished: {0} sectors at 100 %",
     "rescate terminado: {0} sectores al 100 %"),
    ("maps_done_incomplete",
     "rescue incomplete: {0}/{1} sectors finished ({2} %)",
     "rescate incompleto: {0}/{1} sectores terminados ({2} %)"),
    ("maps_diff_equal",
     "maps equal over {0} sectors",
     "mapas iguales en {0} sectores"),
    ("maps_diff_more",
     "  … and {0} more ranges",
     "  … y {0} tramos más"),
    ("maps_diff_differ",
     "maps differ: {0} sectors across {1} ranges",
     "mapas distintos: {0} sectores en {1} tramos"),
    ("maps_merge_mode_bad",
     "unknown merge mode '{0}' (or|and|xor)",
     "modo de fusión desconocido '{0}' (or|and|xor)"),
    ("maps_merge_done",
     "merge ({0}): {1} finished sectors out of {2} — saved to {3}",
     "fusión ({0}): {1} sectores terminados de {2} — guardado en {3}"),
    ("maps_status_bad",
     "unknown status '{0}' (+|-|?)",
     "estado desconocido '{0}' (+|-|?)"),
    ("maps_status_bad_from",
     "unknown status '{0}' in --from",
     "estado desconocido '{0}' en --from"),
    ("maps_shift_bad",
     "--shift needs an integer shift, not '{0}'",
     "--shift necesita un entero de desplazamiento, no '{0}'"),
    ("maps_bad_option",
     "unrecognized option '{0}'",
     "opción no reconocida '{0}'"),
    ("maps_status_bad_types",
     "unknown status '{0}' in --types",
     "estado desconocido '{0}' en --types"),
    ("maps_format_bad",
     "unknown format '{0}' (list|bitmap-be|bitmap-le)",
     "formato desconocido '{0}' (list|bitmap-be|bitmap-le)"),
    ("maps_saved",
     "saved to {0}",
     "guardado en {0}"),
    ("maps_bitmap_done",
     "bitmap ({0}): {1} bytes = {2} sectors — saved to {3}",
     "bitmap ({0}): {1} bytes = {2} sectores — guardado en {3}"),
    ("maps_domain_bad",
     "--domain needs a sector count, not '{0}'",
     "--domain necesita un número de sectores, no '{0}'"),
    ("maps_cant_read",
     "cannot read {0}: {1}",
     "no se puede leer {0}: {1}"),
    ("maps_annotate_done",
     "annotation written to {0} — {1} damage areas (pending {2}, exhausted {3})",
     "anotación escrita en {0} — {1} áreas de daño (pendientes {2}, agotadas {3})"),
    ("maps_dfxml_done",
     "DFXML written to {0} — {1} evidence sectors ({2} map ranges + gaps)",
     "DFXML escrito en {0} — {1} sectores de evidencia ({2} rangos del mapa + huecos)"),
    ("maps_export_done",
     "exported {0} (ddrescue text format) to {1}",
     "exportado {0} (formato de texto ddrescue) a {1}"),
    ("maps_usage",
     "usage: regrow maps <order> [mapfiles] [options]\n  status <map>                     per-status summary (counts, %, sizes, damage areas)\n  done <map>                       exits 0 if the domain is entirely finished\n  annotate <map> --out <file>      commented text copy (header with totals and\n      damage areas; human-readable lines that remain a valid text mapfile;\n      never rewrites the input)\n  diff <mapA> <mapB> [--finished-only]   compare; exits 0 if equal, 1 if they differ\n  merge --mode <or|and|xor> <mapA> <mapB> […] --out <map>   merge what is finished\n  invert <map> --out <map>         finished ↔ pending\n  complete <map> --out <map> [--type +|-|?]   fill unmapped gaps (default -)\n  retype <map> --out <map> --from \"<-?>\" --to <+|-|?>   change statuses\n  shift <map> --out <map> --shift N   shift ranges N sectors (truncates)\n  list <map> [--types \"-|+|?…\"] [--format list|bitmap-be|bitmap-le] [--out F]\n      export blocks (badblocks-style 'start-end' list or 1 bit/sector bitmap)\n  from-list <file> --out <map> [--format list|bitmap-be|bitmap-le] [--domain N]\n      build a map from a badblocks list or a bitmap (listed sectors become pending)\n  import <map-text> --out <map> [--domain N]\n      convert a text mapfile (ddrescue or own export) to binary;\n      without --domain the minimum domain suggested by the text itself is used\n  export <map> --out <text-file>   export to the ddrescue text format\n  dfxml <map> --out <file.xml> [--source LABEL]\n      export DFXML forensic evidence: one byte_run per range (offsets in\n      bytes, status finished/pending/exhausted, gaps as pending) plus\n      sector size and CRC32 fingerprint of the map\n  No order touches disks or images: they operate on mapfiles only.",
     "uso: regrow maps <orden> [mapfiles] [opciones]\n\
         \x20 status <map>                     resumen por estado (conteos, %, tamaños, áreas de daño)\n\
         \x20 done <map>                       sale 0 si el dominio está enteramente terminado\n\
         \x20 annotate <map> --out <archivo>   copia de texto comentada (cabecera con totales y\n\
         \x20     áreas; líneas legibles por humanos que siguen siendo mapfile de texto válido;\n\
         \x20     jamás reescribe la entrada)\n\
         \x20 diff <mapA> <mapB> [--finished-only]   contrastar; sale 0 si iguales, 1 si difieren\n\
         \x20 merge --mode <or|and|xor> <mapA> <mapB> […] --out <map>   fusionar lo terminado\n\
         \x20 invert <map> --out <map>         lo terminado ↔ lo pendiente\n\
         \x20 complete <map> --out <map> [--type +|-|?]   rellenar huecos sin mapear (def -)\n\
         \x20 retype <map> --out <map> --from \"<-?>\" --to <+|-|?>   cambiar estados\n\
         \x20 shift <map> --out <map> --shift N   desplazar rangos N sectores (recorta)\n\
         \x20 list <map> [--types \"-|+|?…\"] [--format list|bitmap-be|bitmap-le] [--out F]\n\
         \x20     exportar bloques (lista estilo badblocks 'inicio-fin' o bitmap 1 bit/sector)\n\
         \x20 from-list <archivo> --out <map> [--format list|bitmap-be|bitmap-le] [--domain N]\n\
         \x20     crear mapa desde una lista badblocks o un bitmap (lo listado queda pendiente)\n\
         \x20 import <map-texto> --out <map> [--domain N]\n\
         \x20     convertir un mapfile de texto (ddrescue o exportación propia) a binario;\n\
         \x20     sin --domain se usa el dominio mínimo sugerido por el propio texto\n\
         \x20 export <map> --out <archivo-texto>   exportar al formato de texto de ddrescue\n\
         \x20 dfxml <map> --out <archivo.xml> [--source ETIQUETA]\n\
         \x20     exportar evidencia forense DFXML: un byte_run por tramo (offsets en\n\
         \x20     bytes, estado finished/pending/exhausted, huecos como pendientes) más\n\
         \x20     tamaño de sector y huella CRC32 del mapa\n\
         Ningún orden toca discos ni imágenes: operan solo sobre mapfiles."),
    ("maps_import_domain_note",
     "note: domain derived from the mapfile text itself ({0} sectors); confirm with --domain if the disk is larger",
     "aviso: dominio derivado del propio mapfile ({0} sectores); \
                             confirme con --domain si el disco es más grande"),
    ("maps_merge_need_two",
     "the merge needs at least two mapfiles",
     "la fusión necesita al menos dos mapfiles"),
    ("maps_list_need_domain",
     "a list's domain must be declared with --domain N",
     "el dominio de una lista debe declararse con --domain N"),
    ("maps_list_empty",
     "the list contains no block of the domain",
     "la lista no contiene ningún bloque del dominio"),
    ("maps_bitmap_empty",
     "empty bitmap",
     "bitmap vacío"),
    ("maps_merge_need_mode",
     "--mode <or|and|xor> is missing",
     "falta --mode <or|and|xor>"),
    ("maps_need_out",
     "--out <destination mapfile> is missing",
     "falta --out <mapfile destino>"),
    ("maps_retype_need_to",
     "retype needs --from \"...\" and --to <+|-|?>",
     "retype necesita --from \"…\" y --to <+|-|?>"),
    ("maps_retype_need_from",
     "retype needs --from \"...\" with the states to change",
     "retype necesita --from \"…\" con los estados a cambiar"),
    ("maps_shift_need",
     "shift needs --shift N (sectors)",
     "shift necesita --shift N (sectores)"),
    ("maps_import_no_domain",
     "cannot derive the domain from the text: use --domain N",
     "no se puede derivar el dominio del texto: use --domain N"),
    ("maps_bitmap_need_out",
     "bitmaps require --out <file> (they are not printed)",
     "los bitmaps requieren --out <archivo> (no se imprimen)"),
    ("maps_annotate_need_out",
     "annotate needs --out <file> (it never rewrites the input)",
     "annotate necesita --out <archivo> (nunca reescribe la entrada)"),
    ("maps_annotate_no_overwrite",
     "annotate does not write over its own input: use a different --out",
     "annotate no escribe sobre su propia entrada: usa --out distinto"),
    ("maps_dfxml_need_out",
     "dfxml needs --out <file.xml>",
     "dfxml necesita --out <archivo.xml>"),
    ("ann_lbl_good",
     "finished",
     "terminado"),
    ("ann_lbl_scraped",
     "exhausted",
     "agotado"),
    ("ann_lbl_pending",
     "pending",
     "pendiente"),
    ("ann_lbl_unmapped",
     "unmapped",
     "sin mapear"),
    ("ann_done_frag",
     " — rescue finished",
     " — rescate terminado"),    ("rec_no_image",
     "the image does not exist or is not a file: {0}",
     "la imagen no existe o no es un fichero: {0}"),
    ("rec_open_err",
     "error opening {0}: {1}",
     "error abriendo {0}: {1}"),
    ("rec_cant_out",
     "cannot create --out {0}: {1}",
     "no se puede crear --out {0}: {1}"),
    ("rec_sigs_read",
     "could not read --sigs {0}: {1}",
     "no se pudo leer --sigs {0}: {1}"),
    ("rec_bad_sig",
     "note: signature ignored: {0}",
     "aviso: firma ignorada: {0}"),
    ("rec_no_sigs",
     "note: --sigs contributes no valid signatures: carving will find nothing",
     "aviso: --sigs no aporta firmas válidas: el tallado no encontrará nada"),
    ("rec_clean",
     "note: interruption requested; recovery stopped cleanly: what was obtained is committed and resumable (same IDs when reprocessing)",
     "aviso: interrupción pedida; la recuperación se detuvo limpio: lo obtenido está comitado y es reanudable (mismos IDs al reprocesar)"),
    ("rec_cant_create",
     "cannot create {0}: {1}",
     "no se puede crear {0}: {1}"),
    ("rec_cant_write",
     "could not write {0}: {1}",
     "no se pudo escribir {0}: {1}"),
    ("rec_cant_publish",
     "could not publish {0}: {1}",
     "no se pudo publicar {0}: {1}"),
    ("rec_sector_read",
     "could not read sector {0}: {1}",
     "no se pudo leer el sector {0}: {1}"),
    ("rec_no_fs",
     "the image presents no recognizable NTFS or FAT32 (NTFS: {0} · FAT32: {1})",
     "la imagen no presenta NTFS ni FAT32 reconocibles (NTFS: {0} · FAT32: {1})"),
    ("rec_degrade",
     "note: without recognizable NTFS or FAT32 the guided part degrades to full-image carving: names and paths are lost ({0} · {1})",
     "aviso: sin NTFS ni FAT32 reconocibles la parte guiada se degrada a tallado de imagen completa: se pierden nombres y rutas ({0} · {1})"),
    ("rec_inv_ntfs",
     "inventoried: {0} entries · directories created: {1} · files extracted: {2} (complete: {3}) · declared gaps: {4} · postponed: {5}",
     "inventoriado: {0} entradas · directorios creados: {1} · ficheros extraídos: {2} (completos: {3}) · huecos declarados: {4} · pospuestos: {5}"),
    ("rec_truncated",
     "note: walk truncated at {0} entries (--max-entries)",
     "aviso: recorrido truncado en {0} entradas (--max-entries)"),
    ("rec_inv_fat32",
     "inventoried (FAT32): {0} entries · directories created: {1} · files extracted: {2} (complete: {3}) · declared gaps: {4} · postponed: {5} · broken chains: {6}",
     "inventoriado (FAT32): {0} entradas · directorios creados: {1} · ficheros extraídos: {2} (completos: {3}) · huecos declarados: {4} · pospuestos: {5} · cadenas cortadas: {6}"),
    ("rec_range_out",
     "note: range {0}..{1} outside the image's domain; declared and skipped",
     "aviso: rango {0}..{1} fuera del dominio de la imagen; se declara y se omite"),
    ("rec_range_unscan",
     "note: range {0}..{1} not scannable ({2}); declared and skipped",
     "aviso: rango {0}..{1} no escaneable ({2}); se declara y se omite"),
    ("rec_carve_done",
     "carved: {0} objects (complete: {1}) · non-scannable ranges declared: {2}",
     "tallado: {0} objetos (completos: {1}) · rangos no escaneables declarados: {2}"),
    ("rec_report_image",
     "cannot write the report over the image: {0}",
     "no se puede escribir el informe sobre la imagen: {0}"),
    ("rec_report_map",
     "cannot write the report over the mapfile: {0}",
     "no se puede escribir el informe sobre el mapfile: {0}"),
    ("rec_report_path",
     "the report path must be a file, not a directory: {0}",
     "la ruta de informe debe ser un fichero, no un directorio: {0}"),
    ("rec_out_file",
     "--out must be a directory (or not exist); {0} is a file or device",
     "--out debe ser un directorio (o no existir); {0} es un fichero o dispositivo"),
    ("rec_missing_value",
     "missing value for {0}",
     "falta valor para {0}"),
    ("rec_carve_bad",
     "--carve needs off|auto|full (received: {0})",
     "--carve necesita off|auto|full (recibido: {0})"),
    ("rec_jobs_bad",
     "--jobs needs a number 1..8: {0}",
     "--jobs necesita un número 1..8: {0}"),
    ("rec_jobs_range",
     "--jobs accepts 1..8 (received: {0})",
     "--jobs admite 1..8 (recibido: {0})"),
    ("rec_bad_flag",
     "unknown flag: {0}",
     "flag desconocido: {0}"),
    ("rec_extra_arg",
     "extra argument: {0}",
     "argumento de más: {0}"),
    ("rec_where_bad",
     "--where needs 'A-B' ranges (received: {0})",
     "--where necesita rangos «A-B» (recibido: {0})"),
    ("rec_where_num",
     "--where needs numeric sectors: '{0}'",
     "--where necesita sectores numéricos: «{0}»"),
    ("rec_where_inverted",
     "--where: inverted range '{0}' (A must be ≤ B)",
     "--where: rango invertido «{0}» (A debe ser ≤ B)"),
    ("rec_usage",
     "usage: regrow recover <image> --map M --out DIR [options]\n  metadata-guided forensic reconstruction (NTFS and FAT32): it reads the\n  image and the map; it writes ONLY under --out; it never touches the image,\n  the map, or any media.\n\noptions:\n  --partition N    work on partition N (1st, 2nd...)\n  --max-entries N  entry cap for the walk (default 1,000,000)\n  --carve M        last-resort carving: off|auto|full (default auto)\n  auto carves only assigned ranges without owner and map pending ones;\n  --where A-B[,C-D] adds extra regions (inclusive sectors)\n  --sigs F         signature file that replaces the base set\n  --jobs N         scanner threads (1..8; the result does not change)\n  --manifest F     JSONL manifest (default: <out>/MANIFIESTO.jsonl)\n  --dfxml F        recovery DFXML (default: <out>/MANIFIESTO.xml)\n",
     "uso: regrow recover <imagen> --map M --out DIR [opciones]\n\
         \x20 reconstrucción forense guiada por metadatos (NTFS y FAT32): lee la\n\
         \x20 imagen y el mapa; escribe SOLO bajo --out; jamás toca la imagen, el\n\
         \x20 mapa ni ningún medio.\n\
         \n\
         opciones:\n\
         \x20 --partition N    trabajar sobre la partición N (1.ª, 2.ª…)\n\
         \x20 --max-entries N  tope de entradas del recorrido (defecto 1.000.000)\n\
         \x20 --carve M        tallado de último recurso: off|auto|full (defecto auto)\n\
         \x20 auto talla solo lo asignado sin dueño y lo pendiente del mapa;\n\
         \x20 --where A-B[,C-D] añade regiones extra (sectores inclusivos)\n\
         \x20 --sigs F         archivo de firmas que reemplaza al juego base\n\
         \x20 --jobs N         hilos del escáner (1..8; el resultado no cambia)\n\
         \x20 --manifest F     manifiesto JSONL (defecto: <out>/MANIFIESTO.jsonl)\n\
         \x20 --dfxml F        DFXML de recuperación (defecto: <out>/MANIFIESTO.xml)\n"),    ("rec_need_partition",
     "--partition needs a number",
     "--partition necesita un número"),
    ("rec_need_max_entries",
     "--max-entries needs a number",
     "--max-entries necesita un número"),
    ("rec_need_image",
     "the image is missing",
     "falta la imagen"),
    ("rec_need_map",
     "recover needs --map (the map is the source of truth for the damage)",
     "recover necesita --map (la fuente de verdad del daño es el mapa)"),
    ("rec_need_out_dir",
     "recover needs --out DIR (where the reconstruction is written)",
     "recover necesita --out DIR (donde escribir lo reconstruido)"),
    ("rec_no_parent",
     "output path has no directory",
     "ruta de salida sin directorio"),
    ("rec_no_name",
     "output path has no name",
     "ruta de salida sin nombre"),
    ("fs_fat_root_bad",
     "invalid FAT32 root cluster: {0}",
     "clúster raíz FAT32 inválido: {0}"),
    ("fs_source_line",
     "source: {0} ({1} sectors)",
     "fuente: {0} ({1} sectores)"),
    ("fs_gpt_backup_bad",
     "GPT backup ({0}): unreadable or without signature",
     "GPT backup ({0}): ilegible o sin firma"),
    ("fs_part_row",
     "  partition {0}: {1}..{2}  {3}  «{4}»  map state: {5}",
     "  partición {0}: {1}..{2}  {3}  «{4}»  estado mapa: {5}"),
    ("fs_gpt_part_sel",
     "GPT partition {0} (sector {1})",
     "GPT partición {0} (sector {1})"),
    ("fs_no_gpt",
     "no GPT partition {0}",
     "no hay partición GPT {0}"),
    ("fs_mbr_row",
     "  MBR entry {0}: type {1}  {2}..{3} {4}",
     "  entrada MBR {0}: tipo {1}  {2}..{3} {4}"),
    ("fs_mbr_sel",
     "MBR entry {0} (sector {1})",
     "MBR entrada {0} (sector {1})"),
    ("fs_no_mbr",
     "no MBR entry {0}",
     "no hay entrada MBR {0}"),
    ("fs_geom_ntfs",
     "geometry: {0} B/sector, {1} sectors/cluster (cluster {2} B), {3} clusters, MFT record {4} B (cpr {5})",
     "geometría: {0} B/sector, {1} sectores/cluster (cluster {2} B), {3} clusters, registro MFT {4} B (cpr {5})"),
    ("fs_geom_fat",
     "geometry: {0} B/sector, {1} sectors/cluster, reserved {2}, {3} FAT × {4} sectors, data starts at {5}, root clusters {6}, fsinfo {7}, backup boot +{8}",
     "geometría: {0} B/sector, {1} sectores/cluster, reservados {2}, {3} FAT × {4} sectores, datos desde {5}, clusters raíz {6}, fsinfo {7}, backup boot +{8}"),
    ("fs_state_fs",
     "  FS state per map: [{0}]",
     "  estado FS según mapa: [{0}]"),
    ("fs_state_fat",
     "  FAT state per map: [{0}]",
     "  estado FAT según mapa: [{0}]"),
    ("fs_bpb_warn",
     "note: BPB unreadable; {0}",
     "aviso: BPB ilegible; {0}"),
    ("fs_mft_line",
     "source: {0} · $MFT at sector {1} ({2} sectors) · {3} records read, {4} unparseable",
     "fuente: {0} · $MFT en sector {1} ({2} sectores) · {3} registros leídos, {4} no parseables"),
    ("fs_report_write_err",
     "error writing report: {0}",
     "error escribiendo informe: {0}"),
    ("fs_usage",
     "usage: regrow fs <status|ls|report> <image|--raw N|--dev PATH> [options]\n  read-only: these commands never write to media, images, or maps.\n\n  status  signatures and layout (MBR/GPT, NTFS/FAT32) with state per map\n  ls      $MFT listing without mounting (deleted entries marked [deleted])\n  report  JSONL pending-range -> affected metadata (needs --map)\n          report --runs: JSONL per entry with its data ranges\n\noptions:\n  --map M          mapfile to label the state of each structure\n  --partition N    work on partition N (1st, 2nd...) instead of sector 0\n  --path PATH      subdirectory to list in ls (default /)\n  --out F          write the report to F (default: standard output)\n  --max-entries N  entry cap for the walk (default 1,000,000)\n  --runs           report: per-entry report (data ranges and damage %)\n",
     "uso: regrow fs <status|ls|report> <imagen|--raw N|--dev PATH> [opciones]\n\
         \x20 solo lectura: estos comandos jamás escriben en medios, imágenes ni mapas.\n\
         \n\
         \x20 status  firmas y layout (MBR/GPT, NTFS/FAT32) con estado según el mapa\n\
         \x20 ls      listado de la $MFT sin montar (borrados marcados como [borrado])\n\
         \x20 report  JSONL tramo-pendiente → metadatos afectados (necesita --map)\n\
         \x20         report --runs: JSONL por entrada con sus tramos de datos\n\
         \n\
         opciones:\n\
         \x20 --map M          mapfile para etiquetar el estado de cada estructura\n\
         \x20 --partition N    trabajar sobre la partición N (1.ª, 2.ª…) en lugar del sector 0\n\
         \x20 --path RUTA      subdirectorio a listar en ls (defecto /)\n\
         \x20 --out F          escribir el informe en F (defecto: salida estándar)\n\
         \x20 --max-entries N  tope de entradas del recorrido (defecto 1.000.000)\n\
         \x20 --runs           report: informe por entrada (tramos de datos y daño %)\n"),
    ("fs_fat_no_data",
     "FAT32 volume without a data area",
     "volumen FAT32 sin área de datos"),
    ("fs_no_ntfs",
     "no NTFS signature on this base (fs ls/report only supports NTFS for now)",
     "no hay firma NTFS en esta base (fs ls/report solo soporta NTFS por ahora)"),
    ("fs_lba_out",
     "LBA outside the partition",
     "LBA fuera de la partición"),
    ("fs_layer_readonly",
     "the fs logical layer never writes",
     "la capa lógica fs nunca escribe"),
    ("fs_mft_unreadable",
     "$MFT is not readable even through its mirror (MFTMirr)",
     "$MFT no es legible ni a través de su espejo (MFTMirr)"),    ("fs_gpt_domain",
     "  usable domain {0}..{1} · entry array at LBA {2}",
     "  dominio utilizable {0}..{1} · array de entradas en LBA {2}"),
    ("fs_base_line",
     "base: {0}",
     "base: {0}"),
    ("fs_bpb_unreadable",
     "BPB unreadable: {0}",
     "BPB ilegible: {0}"),
    ("fs_mft_row",
     "  $MFT     sector {0}  [{1}/map]",
     "  $MFT     sector {0}  [{1}/mapa]"),
    ("fs_mftmirr_row",
     "  MFTMirr  sector {0}  [{1}/map]",
     "  MFTMirr  sector {0}  [{1}/mapa]"),
    ("fs_backup_row",
     "  backup boot sector {0}  [{1}/map]",
     "  backup boot sector {0}  [{1}/mapa]"),
    ("fs_path_not_found",
     "path not found: {0}",
     "ruta no encontrada: {0}"),
    ("fs_ruta_line",
     "path: {0} · {1} entries",
     "ruta: {0} · {1} entradas"),
    ("fs_no_part_table",
     "there is no partition table to choose {0} from",
     "no hay tabla de particiones para elegir {0}"),
    ("fs_report_done",
     "report written to {0}: {1} records scanned, {2} named entries",
     "informe escrito en {0}: {1} registros escaneados, {2} entradas nombradas"),
    ("fs_raw_bad",
     "--raw needs a media number",
     "--raw necesita un número de medio"),
    ("fs_loose_part",
     "the domain is a loose partition (FS signature at sector 0): there is no partition table to select from",
     "el dominio es una partición suelta (firma de FS en el sector 0): no hay tabla de particiones que seleccionar"),
    ("fs_base_sector0",
     "sector 0 of the domain",
     "sector 0 del dominio"),
    ("fs_mbr_protector",
     "GPT protective MBR present (the GPT table was not found or is damaged)",
     "MBR protector GPT presente (la tabla GPT no se encontró o está dañada)"),
    ("fs_boot_read_err",
     "could not read the boot sector",
     "no se pudo leer el sector de arranque"),
    ("fs_base_boot_read_err",
     "could not read the base's boot sector",
     "no se pudo leer el sector de arranque de la base"),
    ("fs_sig_ntfs",
     "NTFS signature present",
     "firma NTFS presente"),
    ("fs_sig_fat32",
     "FAT32 signature present",
     "firma FAT32 presente"),
    ("fs_layout_nderivable",
     "layout not derivable (BPB unreadable and the $MFT was not located)",
     "layout no derivable (BPB ilegible y no se localizó la $MFT)"),
    ("fs_fat_layout_nderivable",
     "layout not derivable (FAT32 BPB unreadable)",
     "layout no derivable (BPB FAT32 ilegible)"),
    ("fs_sig_fat16",
     "FAT16 signature present (full FAT16 parsing is not in this version)",
     "firma FAT16 presente (el parseo completo de FAT16 no está en esta versión)"),
    ("fs_sig_exfat",
     "exFAT signature present (not supported by regrow)",
     "firma exFAT presente (no soportada por regrow)"),
    ("fs_boot_55aa",
     "boot sector with 55AA mark but no known signature",
     "sector de arranque con marca 55AA pero sin firma conocida"),
    ("fs_no_boot",
     "no recognizable boot sector on this base",
     "sin sector de arranque reconocible en esta base"),
    ("fs_bpb_no_mft",
     "BPB unreadable and the $MFT was not located",
     "BPB ilegible y la $MFT no se localizó"),
    ("fs_fat_no_bpb",
     "no valid FAT32 BPB on this base",
     "no hay BPB FAT32 válido en esta base"),
    ("fs_no_root_dir",
     "the root directory was not found in the $MFT",
     "no se encontró el directorio raíz en la $MFT"),
    ("fs_report_need_map",
     "fs report needs --map (the map is the source of truth for the damage)",
     "fs report necesita --map (la fuente de verdad del daño es el mapa)"),
    ("fs_report_close_err",
     "error closing the report",
     "error al cerrar el informe"),
    ("ls_deleted_frag",
     " [deleted]",
     " [borrado]"),
    ("ls_fixups_frag",
     " [doubtful fixups]",
     " [fixups dudosos]"),    ("fs_st_sin_dato",
     "no data",
     "sin dato"),
    ("fs_st_mixto",
     "mixed",
     "mixto"),
    ("fs_need_source",
     "error: the image or --raw/--dev is missing",
     "error: falta la imagen o --raw/--dev"),
    ("fs_sector0_read_err",
     "could not read sector 0",
     "no se pudo leer el sector 0"),
    ("eng_jobs_hdd",
     "--jobs {0} does not apply to a mechanical disk: several threads would only contend for the head (use --jobs 1)",
     "--jobs {0} no aplica a un disco mecánico: varias hebras solo disputarían el cabezal (usa --jobs 1)"),
    ("eng_jobs_unconfirmed",
     "--jobs {0} requires a DETECTED solid-state medium (SSD/NVMe); with the medium unconfirmed regrow does not assume it (use --jobs 1)",
     "--jobs {0} exige medio sólido DETECTADO (SSD/NVMe); con el medio sin confirmar regrow no lo asume (usa --jobs 1)"),
    ("eng_thread_open",
     "thread {0}/{1} could not open its source: {2}",
     "la hebra {0}/{1} no pudo abrir su fuente: {2}"),
    ("eng_thread_died",
     "thread {0}/{1} did not finish: {2}",
     "la hebra {0}/{1} no terminó: {2}"),
    ("src_lba_out",
     "LBA {0} out of range ({1} sectors)",
     "LBA {0} fuera de rango ({1} sectores)"),
    ("src_chunk_out",
     "chunk LBA {0}×{1} out of range",
     "chunk LBA {0}×{1} fuera de rango"),
    ("src_chunk_out_media",
     "chunk LBA {0}×{1} outside the media",
     "chunk LBA {0}×{1} fuera del medio"),
    ("src_short_buffer",
     "buffer of {0} B too short for {1} sectors",
     "búfer de {0} B corto para {1} sectores"),
    ("src_in_use",
     "{0} is in use (mounted or held exclusively by the system): regrow never writes over such a device — unmount it or work on an image",
     "{0} está en uso (montado o retenido en exclusivo por el sistema): regrow jamás escribe sobre un dispositivo así — desmóntalo o trabaja sobre una imagen"),
    ("src_mounted",
     "{0} participates in the mount {1}: regrow does not write over a mounted disk (unmount it first or work on an image)",
     "{0} participa en el montaje {1}: regrow no escribe sobre un disco montado (desmóntalo primero o trabaja sobre una imagen)"),
    ("src_zero_size",
     "{0} has size 0 (is it not a raw disk?)",
     "{0} tiene tamaño 0 (¿no es un disco crudo?)"),
    ("src_small_size",
     "{0} reports only {1} B (< 1 sector of 512 B): unreliable size",
     "{0} reporta solo {1} B (< 1 sector de 512 B): tamaño no fiable"),
    ("src_phys_block",
     "{0} uses physical blocks of {1} B (not supported: 512/1024/2048/4096 are accepted)",
     "{0} usa bloques físicos de {1} B (no soportado: se aceptan 512/1024/2048/4096)"),
    ("src_write_protected",
     "{0} is write-protected (physical media lock): it cannot be written to",
     "{0} está protegido contra escritura (bloqueo físico del medio): no se puede escribir en él"),
    ("src_size_unknown",
     "could not determine the size of {0} ({1})",
     "no se pudo determinar el tamaño de {0} ({1})"),
    ("src_size_unknown2",
     "could not determine the size of {0}: {1}",
     "no se pudo determinar el tamaño de {0}: {1}"),
    ("map_version_bad",
     "unsupported mapfile version: {0} (regrow handles v{1})",
     "versión de mapfile no soportada: {0} (regrow maneja la v{1})"),
    ("map_entry_status_bad",
     "corrupt mapfile: invalid status '{0}'",
     "mapfile corrupto: estado '{0}' inválido"),
    ("map_hex_bad",
     "invalid hex '{0}'",
     "hex inválido '{0}'"),
    ("map_hex_range",
     "hex out of range '{0}'",
     "hex fuera de rango '{0}'"),
    ("ata_not_completed",
     "the ATA command did not complete (host=0x{0} driver=0x{1}); if this media legitimately takes longer, raise --timeout (currently {2} s)",
     "el comando ATA no completó (host=0x{0} driver=0x{1}); si este medio tarda legítimamente, sube --timeout (ahora {2} s)"),
    ("ata_failed",
     "ATA command failed: scsi_status={0} host={1} driver={2} sense_key={3}{4}{5}",
     "comando ATA falló: scsi_status={0} host={1} driver={2} sense_key={3}{4}{5}"),
    ("carve_dup_sig",
     "line {0}: duplicate signature «{1}», ignored",
     "línea {0}: firma duplicada «{1}», ignorada"),
    ("carve_line_bad",
     "line {0}: {1} — record ignored",
     "línea {0}: {1} — registro ignorado"),
    ("carve_missing_fields",
     "missing fields: «{0}» (minimum: name and header)",
     "faltan campos: «{0}» (mínimo: nombre y cabecera)"),
    ("carve_align_bad",
     "invalid align: {0}",
     "align inválido: {0}"),
    ("carve_offset_bad",
     "invalid offset in {0}",
     "offset inválido en {0}"),
    ("carve_hex_bad",
     "invalid hex: {0}",
     "hex inválido: {0}"),
    ("carve_size_bad",
     "invalid size: {0}",
     "tamaño inválido: {0}"),
    ("carve_size_overflow",
     "size overflow: {0}",
     "tamaño desbordado: {0}"),
    ("carve_max_bad",
     "max must be > 0: {0}",
     "max debe ser > 0: {0}"),
    ("carve_sector_err",
     "sector {0}: {1}",
     "sector {0}: {1}"),
    ("eng_jobs_zero",
     "--jobs 0 makes no sense (use 1 to force a single thread)",
     "--jobs 0 no tiene sentido (usa 1 para forzar mono-hilo)"),
    ("eng_thread_no_report",
     "the thread ended without a report (internal failure)",
     "la hebra terminó sin reporte (fallo interno)"),
    ("src_offset_unaligned",
     "offset-based read outside the sector multiple",
     "lectura por offset fuera del múltiplo de sector"),
    ("src_probe_short",
     "probe: short read in block 0",
     "probe: lectura corta en el bloque 0"),
    ("dur_none",
     "no writes",
     "sin escrituras"),
    ("dur_file_fullsync",
     "file: fsync; close with F_FULLFSYNC",
     "fichero: fsync; cierre F_FULLFSYNC"),
    ("dur_file",
     "file: fsync",
     "fichero: fsync"),
    ("dur_raw",
     "raw node: fsync (media cache n/a)",
     "nodo crudo: fsync (caché del medio n/a)"),
    ("map_crc_bad",
     "corrupt mapfile: the CRC does not match (truncated or altered file)",
     "mapfile corrupto: el CRC no cuadra (archivo truncado o alterado)"),
    ("map_entries_size_bad",
     "corrupt mapfile: inconsistent entry sizes",
     "mapfile corrupto: tamaño de entradas inconsistentes"),
    ("map_range_out_domain",
     "corrupt mapfile: range outside the domain",
     "mapfile corrupto: rango fuera del dominio"),
    ("map_ranges_overlap",
     "corrupt mapfile: overlapping ranges",
     "mapfile corrupto: rangos solapados"),
    ("map_text_no_ranges",
     "text mapfile without usable ranges",
     "mapfile de texto sin rangos utilizables"),
    ("ata_pio_incomplete",
     "the PIO-in transfer ended incomplete",
     "la transferencia PIO-in quedó incompleta"),
    ("ata_no_return_desc",
     "the node did not return the ATA registers (the ATA Return Descriptor is missing)",
     "el nodo no devolvió los registros ATA (falta el ATA Return Descriptor)"),
    ("carve_no_header",
     "header missing",
     "falta cabecera"),
    ("dur_panel",
     "sync {0} · compare {1} · {2}",
     "sync {0} · compare {1} · {2}"),    ("src_eof_offset",
     "end of media in offset-based read",
     "fin de medio en lectura por offset"),
    ("src_ioctl_zero",
     "the ioctl returned size 0 (media reports no size)",
     "el ioctl devolvió tamaño 0 (medio sin tamaño reportado)"),
    ("map_truncated",
     "truncated mapfile (incomplete header)",
     "mapfile truncado (cabecera incompleta)"),
    ("map_bad_magic",
     "not a regrow mapfile (unknown header)",
     "no es un mapfile de regrow (cabecera desconocida)"),
    ("ata_no_sg",
     "the node does not accept direct SCSI commands: {0}",
     "el nodo no acepta comandos SCSI directos: {0}"),
    ("ata_bridge_unsupported",
     "the bridge does not support this direct ATA command",
     "la ponta no soporta este comando ATA directo"),
    ("eng_source_open",
     "could not open the source: {0}",
     "no se pudo abrir la fuente: {0}"),
];

static ENV_LANG: OnceLock<Lang> = OnceLock::new();
static OVERRIDE_LANG: OnceLock<Lang> = OnceLock::new();

pub fn parse_lang(v: &str) -> Option<Lang> {
    match v.trim().to_lowercase().as_str() {
        "es" => Some(Lang::Es),
        "en" => Some(Lang::En),
        _ => None,
    }
}

/// Precedencia POSIX: LC_ALL > LANG; `es*` ⇒ español; vacío o desconocido ⇒ inglés.
pub fn detect_lang(env: &dyn Fn(&str) -> Option<String>) -> Lang {
    for name in ["LC_ALL", "LANG"] {
        if let Some(v) = env(name) {
            let v = v.trim().to_lowercase();
            if v.is_empty() {
                continue;
            }
            if v.starts_with("es") {
                return Lang::Es;
            }
            if v.starts_with("en") {
                return Lang::En;
            }
        }
    }
    Lang::En
}

pub fn resolve_lang(ov: Option<Lang>, env: &dyn Fn(&str) -> Option<String>) -> Lang {
    ov.unwrap_or_else(|| detect_lang(env))
}

pub fn init_env() {
    let _ = ENV_LANG.set(detect_lang(&|k| std::env::var(k).ok()));
}

/// Fija el override de idioma para todo el proceso (lo aplica la CLI real;
/// en builds de test nadie lo llama: los tests lo registran solo en CommonOpts).
#[allow(dead_code)]
pub fn set_override(l: Lang) {
    let _ = OVERRIDE_LANG.set(l);
}

pub fn lang() -> Lang {
    OVERRIDE_LANG
        .get()
        .copied()
        .or_else(|| ENV_LANG.get().copied())
        .unwrap_or(Lang::En)
}

pub fn text_for(l: Lang, key: &str) -> std::borrow::Cow<'static, str> {
    for (k, en, es) in TEXTOS {
        if *k == key {
            return std::borrow::Cow::Borrowed(if l == Lang::Es { es } else { en });
        }
    }
    // sin fila: se devuelve la clave tal cual (visible en pantalla, detectable en tests)
    std::borrow::Cow::Owned(key.to_string())
}

pub fn t(key: &str) -> String {
    text_for(lang(), key).into_owned()
}
pub fn tf(key: &str, args: &[&dyn std::fmt::Display]) -> String {
    // Sustitución de pasada única: los tokens {0}..{n} se reemplazan sin que
    // el valor de uno pueda re-tokenizar el resto de la plantilla.
    let tmpl = t(key);
    let cs: Vec<char> = tmpl.chars().collect();
    let mut out = String::with_capacity(tmpl.len() + 24);
    let mut i = 0;
    while i < cs.len() {
        let c = cs[i];
        if c == '{' {
            if i + 1 < cs.len() && cs[i + 1] == '{' { out.push('{'); i += 2; continue; }
            if let Some(j) = cs[i + 1..].iter().position(|&x| x == '}') {
                let name: String = cs[i + 1..i + 1 + j].iter().collect();
                if !name.is_empty() && name.chars().all(|d| d.is_ascii_digit()) {
                    let idx: usize = name.parse().unwrap();
                    if idx < args.len() { out.push_str(&args[idx].to_string()); i += j + 2; continue; }
                }
            }
        } else if c == '}' && i + 1 < cs.len() && cs[i + 1] == '}' {
            out.push('}'); i += 2; continue;
        }
        out.push(c); i += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(map: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let owned: Vec<(String, String)> =
            map.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        move |k: &str| owned.iter().find(|(kk, _)| kk == k).map(|(_, v)| v.clone())
    }

    #[test]
    fn detect_tabla_de_entornos() {
        assert_eq!(detect_lang(&env(&[])), Lang::En, "sin nada: inglés");
        assert_eq!(detect_lang(&env(&[("LANG", "es_ES.UTF-8")])), Lang::Es);
        assert_eq!(detect_lang(&env(&[("LANG", "es_MX.UTF-8")])), Lang::Es);
        assert_eq!(detect_lang(&env(&[("LANG", "fr_FR.UTF-8")])), Lang::En, "desconocido: inglés");
        assert_eq!(detect_lang(&env(&[("LC_ALL", "en_US"), ("LANG", "es_MX")])), Lang::En,
                   "LC_ALL tiene precedencia POSIX");
        assert_eq!(detect_lang(&env(&[("LC_ALL", ""), ("LANG", "es")])), Lang::Es,
                   "LC_ALL vacío se ignora");
        assert_eq!(detect_lang(&env(&[("LC_ALL", "ES")])), Lang::Es, "mayúsculas");
    }

    #[test]
    fn parse_lang_acepta_es_en_rechaza_resto() {
        assert_eq!(parse_lang("es"), Some(Lang::Es));
        assert_eq!(parse_lang("en"), Some(Lang::En));
        assert_eq!(parse_lang("ES"), Some(Lang::Es), "case-insensitive");
        assert_eq!(parse_lang("fr"), None);
        assert_eq!(parse_lang(""), None);
        assert_eq!(parse_lang("español"), None);
    }

    #[test]
    fn override_gana_sobre_entorno() {
        assert_eq!(resolve_lang(Some(Lang::En), &env(&[("LANG", "es_MX")])), Lang::En);
        assert_eq!(resolve_lang(Some(Lang::Es), &env(&[])), Lang::Es);
        assert_eq!(resolve_lang(None, &env(&[("LANG", "es_MX")])), Lang::Es);
    }

    #[test]
    fn text_for_filas_completas_y_espejo() {
        // ninguna fila puede tener idioma vacío ni clave duplicada
        // (identidades intencionadas: vocabulario técnico que ambos idiomas
        // escriben igual — tokens de delta SMART y la cabecera, que solo lleva
        // el acrónimo con sus valores)
        const IDENTICAS: [&str; 9] = ["dl_crc", "dl_media_errors", "dl_wear", "smart_header",
        "smart_delta_item", "ann_row", "fs_base_line", "dur_panel", "carve_sector_err"];
        let mut seen = std::collections::HashSet::new();
        for (k, en, es) in TEXTOS {
            assert!(!en.trim().is_empty() && !es.trim().is_empty(), "fila incompleta: {k}");
            assert!(seen.insert(*k), "clave duplicada: {k}");
            if !IDENTICAS.contains(k) {
                assert_ne!(en, es, "la fila {k} no está realmente traducida");
            }
        }
        assert_eq!(text_for(Lang::En, "degrade_notice"),
                   "note: non-interactive or tiny terminal: text menu (same engine, same guarantees)");
        assert!(text_for(Lang::Es, "degrade_notice").contains("menú de texto"));
        assert_eq!(text_for(Lang::En, "clave_inexistente"), "clave_inexistente",
                   "sin fila: se devuelve la clave (visible en pantallas, detectable en tests)");
    }

    #[test]
    fn tf_interpola() {
        // con override global fijado por main; aquí se prueba la mecánica por fila
        let s = tf("lang_err", &[&"fr"]);
        assert!(s.contains("fr"), "tf debe interpolar sobre la fila activa: {s}");
    }
}
