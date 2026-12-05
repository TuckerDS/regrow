//! Composición de frames para la interfaz viva (spec 006, RNF-1): una
//! pantalla por frame, borde simple, ≤78 columnas y ≤ (alto−1) filas; la
//! última fila de la terminal queda libre para el prompt de la tecla.
//! Las filas las producen los constructores compartidos de `render_text`,
//! así que el degradado y el vivo muestran el MISMO contenido.

/// Columnas máximas del frame (los mockups normativos usan 78).
use crate::textos;

pub const MAX_WIDTH: usize = 78;

/// Filas del cuerpo que caben en una terminal de `h` filas (borde superior,
/// borde inferior y fila de prompt aparte).
pub fn body_rows(h: u16) -> usize {
    (h as usize).saturating_sub(3)
}

/// Frame completo: borde superior con título, filas recortadas/alineadas y
/// borde inferior. Si el contenido no cabe, la última fila avisa cuántas
/// quedan fuera (nunca se pinta a medias sin decirlo).
pub fn frame(title: &str, lines: &[String], w: u16, h: u16) -> Vec<String> {
    let width = (w as usize).clamp(24, MAX_WIDTH);
    let inner = width - 2; // el hueco entre bordes ║ … ║
    let avail = body_rows(h).max(1);

    let mut body: Vec<String> = Vec::with_capacity(lines.len());
    let mut hidden = 0usize;
    let col = inner.saturating_sub(1); // margen de una columna tras ║
    for l in lines {
        // envolver por palabras: un motivo de puerta jamás se trunca
        let segs = wrap(l, col);
        if body.len() + segs.len() > avail {
            hidden += 1;
            continue;
        }
        body.extend(segs);
    }
    if hidden > 0 {
        // la última fila disponible se sacrifica por el aviso honesto
        if body.is_empty() {
            body.push(String::new());
        }
        let last = body.len() - 1;
        body[last] = textos::tf("lay_short_rows", &[&(hidden)]);
    }
    // altura FIJA del frame: siempre h−1 filas (el contenido corto se rellena)
    while body.len() < avail {
        body.push(String::new());
    }

    let mut out = Vec::with_capacity(body.len() + 2);
    out.push(top_border(title, width));
    for l in &body {
        out.push(row(l, inner));
    }
    out.push(format!("╚{}╝", "═".repeat(width - 2)));
    out
}

/// Filas del cuerpo que ocupa una línea al envolverse a `usable` columnas
/// (la misma regla que aplica `frame`). Sin esto, reservar espacio "por línea"
/// miente: una fila de 83 columnas son 2 filas reales del frame.
pub fn wrapped_rows(line: &str, usable: usize) -> usize {
    wrap(line, usable).len()
}

/// Parte una fila en segmentos de `w` columnas, cortando solo en espacios.
/// El margen inicial de la fila se conserva en todos los segmentos (los
/// paneles mantienen su alineación). Una palabra más larga que la columna
/// (ruta patológica) se parte dura.
fn wrap(line: &str, w: usize) -> Vec<String> {
    let prefix: String = line.chars().take_while(|c| *c == ' ').collect();
    let body_w = w.saturating_sub(prefix.chars().count()).max(8);
    let mut segs: Vec<String> = Vec::new();
    let mut cur = String::new();
    for word in line[prefix.len()..].split_whitespace() {
        let wl = word.chars().count();
        if wl > body_w {
            if !cur.is_empty() {
                segs.push(std::mem::take(&mut cur));
            }
            let mut chunk = String::new();
            for c in word.chars() {
                if chunk.chars().count() == body_w {
                    segs.push(std::mem::take(&mut chunk));
                }
                chunk.push(c);
            }
            cur = chunk;
            continue;
        }
        let need = if cur.is_empty() { wl } else { cur.chars().count() + 1 + wl };
        if need > body_w {
            segs.push(std::mem::take(&mut cur));
            cur.push_str(word);
        } else {
            if !cur.is_empty() {
                cur.push(' ');
            }
            cur.push_str(word);
        }
    }
    if !cur.is_empty() {
        segs.push(cur);
    }
    if segs.is_empty() {
        segs.push(String::new());
    }
    segs.into_iter().map(|s| format!("{prefix}{s}")).collect()
}

/// Borde superior: `╔═ TÍTULO ` rellenado con `═` hasta cerrar en `╗`.
fn top_border(title: &str, width: usize) -> String {
    let mut head: String = "╔═ ".chars().collect();
    for c in title.chars().take(width.saturating_sub(5)) {
        head.push(c);
    }
    head.push(' ');
    while head.chars().count() < width - 1 {
        head.push('═');
    }
    head.push('╗');
    head
}

/// Fila de cuerpo: recortada y padsada al ancho exacto entre los bordes.
fn row(line: &str, inner: usize) -> String {
    // entre ║ y ║ hay `inner` columnas; la primera es el espacio de margen
    let text: String = line.chars().take(inner.saturating_sub(1)).collect();
    let pad = inner - 1 - text.chars().count();
    format!("║ {}{}║", text, " ".repeat(pad))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chars(s: &str) -> usize {
        s.chars().count()
    }

    #[test]
    fn frame_bordes_titulo_y_alternancia() {
        let f = frame(
            "MODO SIMPLE",
            &["MENÚ SIMPLE".into(), " 1. Escanear y reparar".into()],
            78,
            24,
        );
        // h−1 filas: deja la última para el prompt
        assert_eq!(f.len(), 23, "frame de 24 filas deja una para el prompt");
        let top = &f[0];
        assert!(top.starts_with("╔═ MODO SIMPLE"), "título en el borde: {top}");
        assert!(top.ends_with('╗'));
        assert_eq!(chars(top), 78);
        assert!(f[1].starts_with('║') && f[1].contains("MENÚ SIMPLE"));
        assert!(f[1].ends_with('║'));
        assert_eq!(chars(&f[1]), 78);
        let bottom = &f[f.len() - 1];
        assert!(bottom.starts_with('╚') && bottom.ends_with('╝'));
        assert_eq!(chars(bottom), 78);
    }

    #[test]
    fn filas_largas_se_envuelven_jamas_se_trunca_un_motivo_de_puerta() {
        // un motivo de puerta largo debe LEERSE ENTERO, aunque el panel sea estrecho
        let motivo = "paralelismo jobs   OFF · sólido no DETECTADO (la puerta es del motor, no de la interfaz, y así se te dice)";
        let f = frame("LANZAMIENTO", &[motivo.into()], 78, 24);
        let texto: String = f.iter().flat_map(|l| l.chars()).collect();
        for word in motivo.split_whitespace() {
            assert!(texto.contains(word), "envolver sin perder palabras: falta {word}");
        }
        assert!(motivo.chars().count() > 78, "el caso es realmente largo");
        // ninguna fila rompe el ancho: todas miden 78
        for row in &f {
            assert_eq!(chars(row), 78, "fila mal cortada: {row}");
        }
        // terminal más estrecha: también envuelve (paneles recompactan al achicar)
        let g = frame("LANZAMIENTO", &[motivo.into()], 50, 24);
        let texto_g: String = g.iter().flat_map(|l| l.chars()).collect();
        for word in motivo.split_whitespace() {
            assert!(texto_g.contains(word), "a 50 columnas falta {word}");
        }
    }

    #[test]
    fn contenido_que_no_cabe_avisa_cuantas_filas_faltan() {
        let lineas: Vec<String> = (1..=40).map(|i| format!("fila {i}")).collect();
        let f = frame("ESTADO", &lineas, 78, 24);
        assert_eq!(f.len(), 23);
        let texto = f.join(" ");
        assert!(texto.contains("more rows"), "debe decir cuántas quedan fuera");
        assert!(!texto.contains("fila 40"), "y no las pinta igual");
    }

    #[test]
    fn cuerpo_calcula_la_fila_del_prompt() {
        // 24 filas de terminal: 1 arriba + 1 abajo + 1 prompt = 21 de cuerpo
        assert_eq!(body_rows(24), 21);
        assert_eq!(body_rows(26), 23);
    }

    #[test]
    fn filas_de_cuenta_lo_que_realmente_envuelve() {
        assert_eq!(wrapped_rows("fila corta", 75), 1);
        // una línea de 80 columnas en un cuerpo de 75 ocupa DOS filas reales
        assert_eq!(wrapped_rows(&"x".repeat(80), 75), 2);
        assert_eq!(wrapped_rows(&"x".repeat(75), 75), 1);
    }
}
