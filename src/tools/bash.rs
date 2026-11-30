use std::process::Command;

use super::arg;

pub fn run(args: &serde_json::Value) -> String {
    let Some(command) = arg(args, "command") else {
        return "error: missing 'command'".into();
    };
    match Command::new("sh").arg("-c").arg(command).output() {
        Ok(out) => {
            let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
            let err = String::from_utf8_lossy(&out.stderr);
            if !err.is_empty() {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(&err);
            }
            if text.is_empty() {
                text.push_str("(no output)");
            }
            text
        }
        Err(e) => format!("error: {e}"),
    }
}
