//! Generate the info schema reference docs (JSON Schemas, ERDs, index) from `INFO_SCHEMA`.
//!
//! cargo run -p dbt-index-core --example info_schema_docs -- --out <dir>
//!
//! Writes `<dir>/info-schema/`.

use std::path::PathBuf;
use std::process::ExitCode;

use dbt_index_core::info_schema::docs;

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let out = match (args.next().as_deref(), args.next(), args.next()) {
        (Some("--out"), Some(dir), None) => PathBuf::from(dir),
        _ => {
            eprintln!("usage: info_schema_docs --out <dir>");
            return ExitCode::from(2);
        }
    };
    match docs::generate(&out) {
        Ok(()) => {
            println!(
                "Wrote info schema docs to {}",
                out.join("info-schema").display()
            );
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("generating info schema docs into {}: {e}", out.display());
            ExitCode::FAILURE
        }
    }
}
