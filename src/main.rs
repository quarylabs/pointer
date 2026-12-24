use std::io;
fn main() -> Result<(), String> {
    let sql = io::read_to_string(io::stdin()).map_err(|e| e.to_string())?;
    for result in pointer::Session::default().execute(&sql)? {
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
    Ok(())
}
