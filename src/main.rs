use std::io::{self, IsTerminal, Read, Write};
use std::process::ExitCode;

fn main() -> io::Result<ExitCode> {
    let mut sql = Vec::new();
    io::stdin().read_to_end(&mut sql)?;
    let results = match pointer::Session::default().execute_bytes(&sql) {
        Ok(results) => results,
        Err(error) => {
            let mut stderr = io::stderr().lock();
            if let Ok(message) = std::str::from_utf8(&error) {
                writeln!(stderr, "Error: {message:?}")?;
            } else if stderr.is_terminal() {
                for line in error.split(|&b| b == b'\n') {
                    writeln!(stderr, "{}", line.escape_ascii())?;
                }
            } else {
                stderr.write_all(&error)?;
                writeln!(stderr)?;
            }
            return Ok(ExitCode::FAILURE);
        }
    };
    for result in results {
        for row in result.rows {
            println!(
                "{}",
                row.iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join("\t")
            );
        }
    }
    Ok(ExitCode::SUCCESS)
}
