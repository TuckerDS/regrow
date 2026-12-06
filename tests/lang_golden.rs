//! T21 (spec 006): regresión de idioma a nivel de proceso.
//!
//! El catálogo (`catalog`) ya se prueba unidad por unidad; aquí se prueba el
//! binario real: los tres caminos del idioma (sin LANG ⇒ inglés, locale
//! es ⇒ español, `--lang en` sobre locale es ⇒ inglés) y el golden de spec
//! 003 LLEVADO al contraste bilingüe: los artefactos que escribe una pasada
//! (mapfile, DISKn.LOG, disklist.cfg y su export de texto) deben ser
//! byte-a-byte idénticos sin importar el idioma de la pantalla. La única
//! excepción es la estampa `Created=<asctime>` del log: es hora local de
//! reloj murano, no gramática, y se enmascara con OK de la spec.
//!
//! Se usa `CARGO_BIN_EXE_regrow` porque `catalog::init_env`/`set_override`
//! son `OnceLock` a nivel de proceso: dentro de un mismo binario de tests
//! no se puede cambiar de idioma sin contaminar los fixtures en inglés.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

/// Directorio de trabajo exclusivo del test: id de proceso + nombre para que
/// dos runs no se pisen.
fn dir_de(prueba: &str) -> PathBuf {
    std::env::temp_dir().join(format!("regrow_t21_{}_{}", std::process::id(), prueba))
}

/// Arranca el binario con el idioma pedido por entorno y stdin cerrado
/// (ninguna pasada de este test debe quedarse esperando una tecla).
fn regrow(dir: &Path, args: &[&str], lang_env: Option<&str>) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_regrow"));
    cmd.current_dir(dir)
        .args(args)
        .env_remove("LC_ALL")
        .env_remove("LANG")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(l) = lang_env {
        cmd.env("LANG", l);
    }
    cmd.output().expect("el binario de regrow debe arrancar")
}

fn texto(o: &Output) -> String {
    let mut s = String::from_utf8_lossy(&o.stdout).into_owned();
    s.push_str(&String::from_utf8_lossy(&o.stderr));
    s
}

/// Pasada repair sobre la misma imagen sintética con el mapfile semilla que
/// deja un tramo pendiente (sectores 10..12, en bytes ddrescue: 0x1400+0x400).
/// `--map` es el mapfile binario donde la pasada anota su resultado.
fn pasada(dir: &Path, idioma: &str, lang_env: Option<&str>, lang_flag: Option<&str>) -> String {
    let img = dir.join("img.raw");
    let seed = dir.join("seed.txt");
    let map = dir.join(format!("run-{idioma}.map"));
    let log = dir.join(format!("glog-{idioma}"));
    let mut args: Vec<&str> = vec!["repair", img.to_str().unwrap(), "--import-map"];
    args.push(seed.to_str().unwrap());
    if let Some(f) = lang_flag {
        args.extend_from_slice(&["--lang", f]);
    }
    args.extend_from_slice(&["--map", map.to_str().unwrap(), "--log-dir", log.to_str().unwrap()]);
    let out = regrow(dir, &args, lang_env);
    assert!(out.status.success(), "pasada {idioma} falló: {}", texto(&out));
    texto(&out)
}

/// El log antes de `Created=`: registros + bloque DISK. Es la parte golden;
/// la estampa horaria queda fuera por acuerdo expreso (spec 003: el asctime
/// es hora local y cambia entre runs).
fn log_antes_de_created(dir: &Path, idioma: &str) -> Vec<u8> {
    let raw = fs::read(dir.join(format!("glog-{idioma}")).join("DISK1.LOG"))
        .expect("la pasada debe escribir DISK1.LOG");
    let pos = raw
        .windows(b"Created=".len())
        .position(|w| w == b"Created=")
        .expect("el footer del log lleva su Created=<asctime>");
    raw[..pos].to_vec()
}

#[test]
fn los_tres_caminos_del_idioma_no_tocan_los_artefactos() {
    let dir = dir_de("golden");
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();

    // Imagen sintética determinista de 64 sectores (jamás un disco real).
    let img: Vec<u8> = (0..32768u32).map(|b| ((b * 7 + 13) % 251) as u8).collect();
    fs::write(dir.join("img.raw"), &img).unwrap();
    // Semilla ddrescue en BYTES: 0..10 sanos, 10..12 pendientes (?), 12..64 sanos.
    fs::write(
        dir.join("seed.txt"),
        "# Mapfile. Created by GNU ddrescue version 1.29\n\
         #      pos        size  status\n\
         0x00000000  0x00001400  +\n\
         0x00001400  0x00000400  ?\n\
         0x00001800  0x00006800  +\n",
    )
    .unwrap();

    // 1) Sin LANG ni LC_ALL ⇒ inglés por defecto (RF-11).
    let en = pasada(&dir, "en", None, None);
    assert!(en.contains("log written"), "{en}");
    assert!(en.contains("damaged sectors recovered"), "{en}");
    assert!(!en.contains("log escrito"), "sin LANG no puede salir español");

    // 2) Locale es_MX ⇒ español.
    let es = pasada(&dir, "es", Some("es_MX.UTF-8"), None);
    assert!(es.contains("log escrito"), "{es}");
    assert!(es.contains("sectores dañados recuperados"), "{es}");
    assert!(!es.contains("log written"), "con locale es no puede salir inglés");

    // 3) `--lang en` gana sobre el locale es.
    let ov = pasada(&dir, "ov", Some("es_MX.UTF-8"), Some("en"));
    assert!(ov.contains("log written"), "{ov}");
    assert!(!ov.contains("log escrito"), "--lang en debe ganar al locale: {ov}");

    // Golden cruzado: mapfile binario idéntico byte a byte en los tres caminos.
    let base = fs::read(dir.join("run-en.map")).expect("la pasada anota su mapfile");
    for id in ["es", "ov"] {
        let otro = fs::read(dir.join(format!("run-{id}.map"))).unwrap();
        assert_eq!(base, otro, "el mapfile no puede depender del idioma");
    }

    // Golden cruzado: DISK1.LOG idéntico salvo la estampa Created=.
    let log_en = log_antes_de_created(&dir, "en");
    for id in ["es", "ov"] {
        assert_eq!(log_en, log_antes_de_created(&dir, id), "la gramática del log no cambia con el idioma");
    }

    // Golden cruzado: el mapa de unidades (disklist.cfg) tampoco.
    let dl = fs::read(dir.join("glog-en").join("disklist.cfg")).unwrap();
    for id in ["es", "ov"] {
        assert_eq!(dl, fs::read(dir.join(format!("glog-{id}")).join("disklist.cfg")).unwrap());
    }

    // Golden cruzado: export de texto (formato ddrescue) idéntico, y su
    // cabecera estructural es la misma en ambos idiomas (gramática, no interfaz).
    for id in ["en", "es"] {
        let out = regrow(
            &dir,
            &["maps", "export", &format!("run-{id}.map"), "--out", &format!("exp-{id}.txt")],
            if id == "es" { Some("es_MX.UTF-8") } else { None },
        );
        assert!(out.status.success(), "export {id}: {}", texto(&out));
    }
    let exp_en = fs::read(dir.join("exp-en.txt")).unwrap();
    assert_eq!(exp_en, fs::read(dir.join("exp-es.txt")).unwrap(), "el export no puede depender del idioma");
    assert!(exp_en.starts_with(b"# Mapfile. Created by regrow"), "la cabecera golden intacta");

    fs::remove_dir_all(&dir).ok();
}

#[test]
fn la_ayuda_del_binario_sale_en_el_idioma_detectado() {
    let dir = dir_de("ayuda");
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();

    // Verbo desconocido ⇒ la ayuda, sin tocar ningún medio.
    let en = regrow(&dir, &["noexiste"], None);
    assert!(texto(&en).contains("usage: regrow"), "sin LANG: ayuda en inglés");

    let es = regrow(&dir, &["noexiste"], Some("es_MX.UTF-8"));
    assert!(texto(&es).contains("uso: regrow"), "con locale es: ayuda en español");

    fs::remove_dir_all(&dir).ok();
}

#[test]
fn el_verbo_fix_describe_en_el_idioma_detectado() {
    // T1 (spec 008): `fix` describe en el idioma detectado; la ayuda general
    // anuncia el verbo; un pedido válido refus honesto sin tocar nada.
    let dir = dir_de("fix_ayuda");
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();

    let en = regrow(&dir, &["fix"], None);
    let t_en = texto(&en);
    assert!(t_en.contains("usage: regrow fix"), "sin LANG: describe en inglés: {t_en}");
    assert!(t_en.contains("fix gpt") && t_en.contains("bootsector"), "describe ambos objetivos");
    assert_eq!(en.status.code(), Some(2));

    let es = regrow(&dir, &["fix"], Some("es_MX.UTF-8"));
    let t_es = texto(&es);
    assert!(t_es.contains("uso: regrow fix"), "con locale es: describe en español: {t_es}");
    assert!(t_es.contains("reparación") && t_es.contains("REPARAR"), "la palabra y el verbo en español");
    assert_eq!(es.status.code(), Some(2));

    // La ayuda general anuncia el verbo nuevo sin tocar las líneas existentes.
    let ay = regrow(&dir, &["noexiste"], None);
    assert!(texto(&ay).contains("regrow fix"), "la ayuda general incluye fix");

    // Pedido válido pero aún en construcción (C0): refus 1, cero artefactos.
    fs::write(dir.join("img.raw"), vec![0u8; 1024]).unwrap();
    let wip = regrow(&dir, &["fix", "gpt", "img.raw"], None);
    assert_eq!(wip.status.code(), Some(1), "C0 refus honesto: {:?}", texto(&wip));
    assert!(texto(&wip).contains("under construction"), "aviso en inglés sin LANG");
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 1, "describe y refus no escriben artefactos");

    let wip_es = regrow(&dir, &["fix", "bootsector", "img.raw", "--partition", "1"], Some("es_MX.UTF-8"));
    assert_eq!(wip_es.status.code(), Some(1));
    assert!(texto(&wip_es).contains("construcción"), "aviso en español con locale es");

    fs::remove_dir_all(&dir).ok();
}
