use serde::Serialize;

use crate::exit_code::CliError;
use crate::output::{
    OutputConfig, write_stdout_json_pretty, write_stdout_jsonl_item, write_stdout_str,
};

#[derive(Debug, Serialize)]
struct VersionInfo {
    name: &'static str,
    version: &'static str,
    os: &'static str,
    arch: &'static str,
    repository: &'static str,
}

pub fn run(output: OutputConfig) -> Result<(), CliError> {
    let info = VersionInfo {
        name: "tdln",
        version: env!("CARGO_PKG_VERSION"),
        os: std::env::consts::OS,
        arch: std::env::consts::ARCH,
        repository: "https://github.com/beautifulrem/tdl-next",
    };

    if output.json {
        return write_stdout_json_pretty(&info);
    }
    if output.jsonl {
        return write_stdout_jsonl_item(&info);
    }

    let text = format!(
        "Version: {}\nOS/Arch: {}/{}\nRepository: {}\n",
        info.version, info.os, info.arch, info.repository
    );
    write_stdout_str(&text)
}
