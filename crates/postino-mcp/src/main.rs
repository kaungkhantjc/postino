//! Standalone STDIO MCP server executable for Postino (`postino-mcp`).

use std::process::ExitCode;

fn main() -> ExitCode {
    match postino_mcp::run_stdio() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("postino-mcp: {error}");
            ExitCode::FAILURE
        }
    }
}
