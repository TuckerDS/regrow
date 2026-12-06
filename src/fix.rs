//! Capa lógica de escritura (spec 008): reparación de estructuras de arranque
//! desde sus contrapartes sanas. El flujo completo es dictamen → plan → vista
//! previa → palabra → respaldo → escritura → manifiesto → revalidación →
//! retroceso. En C0 (T1) el verbo existe, parsea y describe; mientras el
//! dictamen y el plan no llegan (C1–C2) y las escrituras no se habilitan (C4),
//! un pedido válido recibe un refus honesto: cero lecturas, cero escrituras.

use std::process::ExitCode;

use crate::catalog;

/// Banco de pruebas sintético (T2): solo existe para los tests.
#[cfg(test)]
pub(crate) mod lab;

/// Qué estructura se va a reparar (D1: verbo propio `fix` con objetivo).
enum Target {
    Gpt,
    Bootsector,
}

/// Pedido de reparación parseado. C0 valida objetivo, dominio y partición;
/// las banderas del flujo completo (--dry-run, --fix-mbr, --restore-from,
/// respaldos, --map, --sync, --yes) llegan con sus consumidores (T7–T12).
struct FixArgs {
    target: Target,
    image: Option<String>,
    raw: Option<usize>,
    dev: Option<String>,
    partition: Option<usize>,
}

pub(crate) fn cli_fix(args: &[String]) -> ExitCode {
    if args.is_empty() || matches!(args[0].as_str(), "help" | "--help" | "-h") {
        return usage_fix();
    }
    let target = match args[0].as_str() {
        "gpt" => Target::Gpt,
        "bootsector" => Target::Bootsector,
        _ => return usage_fix(),
    };
    let a = match parse_fix_args(target, &args[1..]) {
        Ok(a) => a,
        Err(e) => return fix_err(format!("error: {e}")),
    };
    run_fix(&a)
}

fn parse_fix_args(target: Target, rest: &[String]) -> Result<FixArgs, String> {
    let mut a = FixArgs { target, image: None, raw: None, dev: None, partition: None };
    let mut i = 0usize;
    while i < rest.len() {
        let flag = rest[i].as_str();
        // consume el valor del flag: avanza i sobre él (como los CLI de fs/recover)
        let mut next = |name: &str| -> Result<String, String> {
            if i + 1 < rest.len() {
                i += 1;
                Ok(rest[i].clone())
            } else {
                Err(catalog::tf("rec_missing_value", &[&(name)]))
            }
        };
        match flag {
            "--dev" => a.dev = Some(next("--dev")?),
            "--raw" => a.raw = Some(next("--raw")?.parse().map_err(|_| catalog::t("fs_raw_bad"))?),
            "--partition" => {
                let n: usize =
                    next("--partition")?.parse().map_err(|_| catalog::t("rec_need_partition"))?;
                if n == 0 {
                    return Err(catalog::t("fix_partition_one"));
                }
                a.partition = Some(n);
            }
            _ if flag.starts_with('-') => return Err(catalog::tf("rec_bad_flag", &[&(flag)])),
            _ => {
                if a.image.is_some() {
                    return Err(catalog::t("fix_two_sources"));
                }
                a.image = Some(rest[i].clone());
            }
        }
        i += 1;
    }
    // Dominio exactamente uno (imagen | --raw | --dev), como en fs.
    let dominios = [a.image.is_some(), a.raw.is_some(), a.dev.is_some()]
        .iter()
        .filter(|x| **x)
        .count();
    if dominios == 0 {
        return Err(catalog::t("fs_need_source"));
    }
    if dominios > 1 {
        return Err(catalog::t("fix_two_sources"));
    }
    match a.target {
        // GPT pertenece a la tabla del disco: la partición solo aplica a bootsector.
        Target::Gpt => {
            if a.partition.is_some() {
                return Err(catalog::t("fix_gpt_no_partition"));
            }
        }
        Target::Bootsector => {
            if a.partition.is_none() {
                return Err(catalog::t("rec_need_partition"));
            }
        }
    }
    Ok(a)
}

/// C0 (T1): el pedido válido se acepta y refus honesto — el dictamen, el plan
/// y las escrituras llegan en C1–C4. Cero sectores leídos, cero escritos.
fn run_fix(a: &FixArgs) -> ExitCode {
    let target = match a.target {
        Target::Gpt => "gpt",
        Target::Bootsector => "bootsector",
    };
    eprintln_safe!("{}", catalog::tf("fix_wip", &[&(target.to_string())]));
    ExitCode::from(1)
}

fn usage_fix() -> ExitCode {
    eprintln_safe!("{}", catalog::t("fix_usage"));
    ExitCode::from(2)
}

fn fix_err(msg: String) -> ExitCode {
    eprintln_safe!("{msg}");
    ExitCode::from(2)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::ExitCode;

    fn arg(s: &str) -> String {
        s.to_string()
    }

    #[test]
    fn fix_sin_subcomando_describe_con_codigo_2() {
        assert_eq!(cli_fix(&[]), ExitCode::from(2));
    }

    #[test]
    fn fix_ayuda_describe_con_codigo_2() {
        assert_eq!(cli_fix(&[arg("help")]), ExitCode::from(2));
        assert_eq!(cli_fix(&[arg("--help")]), ExitCode::from(2));
    }

    #[test]
    fn fix_subcomando_desconocido_describe() {
        assert_eq!(cli_fix(&[arg("nada")]), ExitCode::from(2));
    }

    #[test]
    fn fix_gpt_sin_destino_refusa() {
        assert_eq!(cli_fix(&[arg("gpt")]), ExitCode::from(2));
    }

    #[test]
    fn fix_gpt_con_dos_destinos_refusa() {
        assert_eq!(
            cli_fix(&[arg("gpt"), arg("img.raw"), arg("--dev"), arg("/dev/disk4")]),
            ExitCode::from(2)
        );
    }

    #[test]
    fn fix_bootsector_exige_particion_valida() {
        assert_eq!(cli_fix(&[arg("bootsector"), arg("img.raw")]), ExitCode::from(2));
        assert_eq!(
            cli_fix(&[arg("bootsector"), arg("img.raw"), arg("--partition"), arg("0")]),
            ExitCode::from(2)
        );
        assert_eq!(
            cli_fix(&[arg("bootsector"), arg("img.raw"), arg("--partition"), arg("x")]),
            ExitCode::from(2)
        );
    }

    #[test]
    fn fix_gpt_rechaza_particion() {
        assert_eq!(
            cli_fix(&[arg("gpt"), arg("img.raw"), arg("--partition"), arg("1")]),
            ExitCode::from(2)
        );
    }

    #[test]
    fn fix_bandera_desconocida_refusa() {
        assert_eq!(cli_fix(&[arg("gpt"), arg("img.raw"), arg("--inventada")]), ExitCode::from(2));
    }

    #[test]
    fn fix_gpt_valido_refusa_honesto_sin_tocar_nada() {
        // C0: el pedido válido se acepta pero refus (aún sin escrituras
        // habilitadas) y no toca NADA: ni el dominio ni su alrededor.
        let dir = std::env::temp_dir().join(format!("regrow_fix_t1_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let img = dir.join("img.raw");
        std::fs::write(&img, vec![0u8; 1024]).unwrap();
        let code = cli_fix(&[arg("gpt"), img.to_string_lossy().into_owned()]);
        assert_eq!(code, ExitCode::from(1), "C0: pedido válido refus honesto con código 1");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1, "solo la imagen de prueba: sin sidecars ni manifiestos");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fix_bootsector_valido_refusa_honesto() {
        assert_eq!(
            cli_fix(&[arg("bootsector"), arg("img.raw"), arg("--partition"), arg("1")]),
            ExitCode::from(1)
        );
        // los dominios crudos también se parsean y refus igual
        assert_eq!(cli_fix(&[arg("gpt"), arg("--raw"), arg("1")]), ExitCode::from(1));
        assert_eq!(cli_fix(&[arg("gpt"), arg("--dev"), arg("/dev/disk9")]), ExitCode::from(1));
    }
}
