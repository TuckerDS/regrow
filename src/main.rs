// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 TuckerDS
//! Bin trivial: toda la lógica vive en la librería `regrow`. El bin existe
//! solo para tener un ejecutable; la librería es la que documenta rustdoc y
//! ejecuta los doc-tests (RF-5/RF-6).
fn main() -> std::process::ExitCode {
    regrow::run_cli()
}
