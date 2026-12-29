use std::io::{self, IsTerminal, Read, Write};
use std::process::ExitCode;

fn main() -> io::Result<ExitCode> {
    let mut sql = Vec::new();
    io::stdin().read_to_end(&mut sql)?;
    let results = match pointer::Session::default().execute_bytes(&sql) {
        Ok(results) => results,
        Err(mut error) => {
            let mut stderr = io::stderr().lock();
            if let Ok(message) = std::str::from_utf8(&error) {
                writeln!(stderr, "Error: {message:?}")?;
            } else {
                if stderr.is_terminal() {
                    // Keep one display column per source byte for the caret.
                    for byte in &mut error {
                        if !matches!(*byte, b'\n' | b' '..=b'~') {
                            *byte = b'?';
                        }
                    }
                }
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
