#!/usr/bin/env python3
# -*- coding: utf-8 -*-
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 TuckerDS
"""idiom_audit.py — auditor de identificadores españoles en el código (spec 007).

Recorre `src/` y lista las DECLARACIONES (fn, struct, enum, trait, type, const,
static, mod, campos de struct y variantes de enum) cuyo nombre contiene
segmentos en español. Excluye las regiones `#[cfg(test)]` (los tests conservan
sus nombres en español por RF-3). Aplica la allowlist de
`scripts/idiom_allowlist.txt` (gramática de datos, homógrafos, FFI, claves del
catálogo). Salida: una línea por hallazgo + conteo. Criterio RNF-4: al cierre
del bloque 007 el conteo fuera de allowlist debe ser 0.

Vocabulario: los segmentos se comparan contra una lista viva de palabras
españolas (abajo). Un nombre se marca si CUALQUIER segmento es español; los
homógrafos legítimos (sector, media, panel…) se eximen por allowlist.

Uso:
    python3 scripts/idiom_audit.py            # resume por archivo + total
    python3 scripts/idiom_audit.py --all      # además, cada hallazgo
"""
import os
import re
import sys

REPO = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
SRC = os.path.join(REPO, "src")
ALLOWLIST = os.path.join(REPO, "scripts", "idiom_allowlist.txt")

# Segmentos en español (vocabulario vivo del auditor). Homógrafos exactos con
# el inglés (sector, media, panel, cursor, total, error) NO entran aquí: se
# eximen por allowlist con su justificación.
SPANISH = {
    # navegación / máquina de estados
    "pasadas", "pasada", "rescate", "mapas", "medio", "objetivo", "ajuste",
    "estado", "reanudar", "islotes", "islote", "ventana", "cierre",
    "pendientes", "pendiente", "ninguna", "ninguno", "abortada", "abortado",
    "cambiar", "rango", "modo", "notas", "resumen", "ir", "volver",
    "ejecutar", "ligero", "pedir", "palabra", "sobreescritura", "ruta",
    "terminar", "salir", "salida", "nada", "confirmacion", "confirmar",
    "nuevo", "nueva", "marcar", "cola", "previa", "tramos", "tramo",
    "maestro", "maestros", "reintentos", "bloque", "cuerpo", "barra",
    "pie", "filas", "fila", "opciones", "pausa", "pausado", "vista",
    "ejecucion", "detener", "nombre", "archivo", "derivada", "derivado",
    "escribir", "artefacto", "escritura", "lectura", "copia", "clonado",
    "clonar", "borrados", "borrado", "dueño", "dono", "dueños", "firma",
    "toca", "tambien", "propias", "propia", "promesa", "reprogramar",
    "textos", "texto", "clave", "claves", "mensaje", "mensajes", "aviso",
    "avisos", "alerta", "advertencia", "candidatos", "cubrir", "cubre",
    "vacío", "vacio", "vacios", "entero", "enteros", "sector",  # homógrafo: allowlist
    "sectores", "tamano", "tamaño", "duracion", "duración", "velocidad",
    "rapido", "rápido", "lento", "lentos", "corto", "corta", "largo",
    "larga", "abortar", "metadatos", "ambos", "ambas", "arranque",
    "heredado", "heredados", "huella", "huellas", "muestra", "muestras",
    "prueba", "pruebas", "umbral", "celda", "celdas", "columna",
    "columnas", "fila", "cabecera", "sufijo", "prefijo", "idioma",
    "idiomas", "español", "espanol", "ingles", "inglés", "bilingue",
    "bilingüe", "ventanas", "mapeado", "mapeada", "mapfile",  # término técnico: allowlist
    "tramo", "curador", "hilo", "hilos", "cuello", "botella", "cerrar",
    "apertura", "abrir", "abierto", "abierta", "cerrado", "cerrada",
    "activos", "activas", "fijos", "fijo", "fija", "reales", "real",
    "falso", "falsa", "verdadero", "cierto", "ajuste", "ajustes",
    "ajustar", "ajustado", "puerta", "puertas", "garantía", "garantia",
    "conserva", "conservar", "preserva", "preservar", "respaldo",
    "respaldos", "sobrescribir", "sobrescrito", "sobrescrita", "borrar",
    "renombrar", "renombrado", "movido", "movida", "mover", "copiar",
    "pegar", "cortar", "buscar", "busqueda", "búsqueda", "encontrar",
    "hallar", "hallazgo", "hallazgos", "registro", "registros", "bitacora",
    "bitácora", "informe", "informes", "panel",  # homógrafo: allowlist
    "paneles", "pantalla", "pantallas", "tecla", "teclas", "pulsar",
    "pulsado", "cursor",  # homógrafo: allowlist
    "topes", "tope", "cupo", "limite", "límite", "limites", "límites",
    "promedio", "media",  # homógrafo: allowlist
    "tasas", "tasa", "razón", "razon", "motivo", "motivos", "causa",
    "causas", "efecto", "efectos", "etapa", "etapas", "fase", "fases",
    "turno", "turnos", "ronda", "rondas", "tanda", "tandas", "pasada",
    "vigia",  # el módulo español del vigía (se renombra a watch en C4)
    "dueo",  # dueño sin tilde (campos del manifiesto)
    "pasadas", "avance", "avanzar", "retroceso", "adelante", "detras",
    "detrás", "cerca", "lejos", "primero", "primera", "ultimo", "último",
    "ultima", "última", "segundo", "segunda", "siguiente", "anterior",
    "junta", "juntas", "junto", "juntos", "misma", "mismo", "mismos",
    "otras", "otro", "otros", "otra", "ningun", "ningunas", "varias",
    "varios", "muchas", "muchos", "pocos", "pocas", "grandes", "grande",
    "pequeños", "pequeño", "pequeña", "menores", "mayores", "nuevas",
    "nuevos", "viejo", "vieja", "viejos", "antiguo", "antigua",
    "actual", "actuales", "nuevo", "nueva", "total",  # homógrafo: allowlist
    "totales", "parcial", "parciales", "completo", "completa", "entero",
    "entera", "mitad", "doble", "triplo", "simple", "simples", "doble",
    "senales", "señales", "senial", "señal", "marca", "marcas", "marcado",
    "marcada", "marcados", "tapar", "tapado", "hueco", "huecos",
    "agotado", "agotada", "agotados", "agotadas", "legible", "legibles",
    "ilegible", "ilegibles", "fragil", "frágil", "fragiles", "frágiles",
    "roto", "rota", "rotos", "rotas", "danado", "dañado", "danados",
    "dañados", "sano", "sana", "sanos", "sanas", "muerto", "muerta",
    "muertos", "muertas", "vivo", "viva", "vivos", "vivas", "lleno",
    "llena", "vaciar", "vaciado", "llenar", "cabida", "cabecen", "cabecer",
    "quepa", "quepan", "quepo", "cabe", "caben", "puede", "pueden",
    "pueda", "puedan", "debe", "deben", "deba", "deban", "tiene",
    "tienen", "tenga", "tengan", "hace", "hacen", "haga", "hagan",
    "vale", "valen", "sirve", "sirven", "importa", "importan", "basta",
    "alcanza", "alcanzan", "falta", "faltan", "sobra", "sobran",
    "sobra", "existe", "existen", "aparece", "aparecen", "desaparece",
    "queda", "quedan", "quede", "queden", "lleva", "llevan", "trae",
    "traen", "llevaba", "guarda", "guardan", "guardar", "guardado",
}

DECL_FNS = re.compile(r"\bfn\s+([A-Za-z_][A-Za-z0-9_]*)\s*[(<]")
DECL_KINDS = re.compile(r"\b(struct|enum|trait|union|type)\s+([A-Za-z_][A-Za-z0-9_]*)")
DECL_CST = re.compile(r"\b(const|static)\s+([A-Za-z_][A-Za-z0-9_]*)\s*[:=]")
DECL_MOD = re.compile(r"\bmod\s+([a-z_][a-z0-9_]*)\s*[;{]")
FIELD = re.compile(r"^\s*(?:pub(?:\([^)]*\))?\s+)?([a-z_][a-z0-9_]*)\s*:\s*[^:=]")
VARIANT = re.compile(r"^\s*([A-Z][A-Za-z0-9_]*)\s*(?:\{|\(|,|;|$)")
CFG_TEST = re.compile(r"#\s*\[\s*cfg\s*\(\s*test")

# segmentación: snake_case y PascalCase
def segments(name: str):
    parts = []
    for piece in name.split("_"):
        cur = []
        for ch in piece:
            if ch.isupper() and cur:
                parts.append("".join(cur).lower())
                cur = [ch]
            else:
                cur.append(ch)
        if cur:
            parts.append("".join(cur).lower())
    return parts


def load_allowlist():
    exact, prefix, segs = set(), set(), set()
    if not os.path.exists(ALLOWLIST):
        return exact, prefix, segs
    with open(ALLOWLIST, encoding="utf-8") as fh:
        for raw in fh:
            line = raw.split("#", 1)[0].strip()
            if not line:
                continue
            if line.startswith("prefix:"):
                prefix.add(line[len("prefix:"):])
            elif line.startswith("seg:"):
                segs.add(line[len("seg:"):])
            else:
                exact.add(line)
    return exact, prefix, segs


def exempt(name, exact, prefixes, segs):
    if name in exact:
        return True
    if any(name.startswith(p) for p in prefixes):
        return True
    return all(s in segs or s not in SPANISH for s in segments(name))


def strip_tests(text: str) -> str:
    """Elimina regiones #[cfg(test)] (bloques balanceados o desde `mod tests`)."""
    lines = text.splitlines()
    out = []
    i = 0
    n = len(lines)
    while i < n:
        line = lines[i]
        is_cfg = bool(CFG_TEST.search(line))
        is_mod_tests = re.search(r"\bmod\s+tests\b", line)
        if (is_cfg or is_mod_tests) and "{" in "".join(lines[i:i + 2]):
            # saltar el bloque balanceado (desde la llave de apertura)
            j = i
            while j < n and "{" not in lines[j]:
                j += 1
            depth = 0
            while j < n:
                depth += lines[j].count("{") - lines[j].count("}")
                j += 1
                if depth <= 0:
                    break
            i = j
            continue
        out.append(line)
        i += 1
    return "\n".join(out)


def audit_file(path, exact, prefix, segs):
    with open(path, encoding="utf-8") as fh:
        text = fh.read()
    text = strip_tests(text)
    hits = []
    lines = text.splitlines()
    # estado: cuerpo de struct/enum abierto
    body_kind, body_depth, depth_at_open = None, 0, 0
    depth = 0
    pending_span = None  # exentar span de un `struct X` mientras se parsean campos
    for idx, line in enumerate(lines):
        stripped = line.strip()
        if stripped.startswith("//") or stripped.startswith("///"):
            continue
        m = DECL_FNS.search(line)
        if m:
            hits.append(("fn", m.group(1), idx + 1))
        m = DECL_KINDS.search(line)
        if m:
            kind, name = m.group(1), m.group(2)
            hits.append((kind, name, idx + 1))
            if kind in ("struct", "enum", "union") and "{" in line:
                body_kind, body_depth = kind, depth + line[:].count("{")
                depth_at_open = depth
        m = DECL_CST.search(line)
        if m:
            hits.append(("const", m.group(2), idx + 1))
        m = DECL_MOD.search(line)
        if m:
            hits.append(("mod", m.group(1), idx + 1))
        # campos/variantes dentro de un cuerpo abierto (a una llave del body)
        if body_kind is not None:
            if depth - depth_at_open == 1:
                if body_kind in ("struct", "union"):
                    fm = FIELD.match(line)
                    if fm and fm.group(1) not in ("fn", "impl", "let"):
                        hits.append(("field", fm.group(1), idx + 1))
                else:
                    vm = VARIANT.match(line)
                    if vm:
                        hits.append(("variant", vm.group(1), idx + 1))
            if "}" in line and depth + line.count("{") - line.count("}") <= depth_at_open:
                body_kind = None
        depth += line.count("{") - line.count("}")
        if depth < 0:
            depth = 0
    # filtrar por idioma y allowlist
    flagged = []
    for kind, name, ln in hits:
        segs_name = segments(name)
        if not any(s in SPANISH for s in segs_name):
            continue
        if exempt(name, exact, prefix, segs):
            continue
        flagged.append((kind, name, ln))
    return flagged


def main():
    show_all = "--all" in sys.argv
    exact, prefixes, segs = load_allowlist()
    total = 0
    per_file = []
    for root, _dirs, files in os.walk(SRC):
        for f in sorted(files):
            if not f.endswith(".rs"):
                continue
            path = os.path.join(root, f)
            hits = audit_file(path, exact, prefixes, segs)
            if hits:
                rel = os.path.relpath(path, REPO)
                per_file.append((rel, hits))
                total += len(hits)
                if show_all:
                    for kind, name, ln in hits:
                        print(f"{rel}:{ln}: {kind} {name}")
    for rel, hits in per_file:
        names = ", ".join(sorted({n for _k, n, _l in hits}))
        print(f"{rel}: {len(hits)} → {names}")
    print(f"\nTOTAL declarados en español fuera de allowlist: {total}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
