//! `write`: a whole file, with missing parent folders created.

use serde::Deserialize;

use super::{FileDiff, ToolContext, ToolOutput, blocking, resolve, text_output};

#[derive(Deserialize)]
pub struct Args {
    path: String,
    content: String,
}

pub async fn run(args: Args, ctx: &ToolContext) -> Result<ToolOutput, String> {
    let path = resolve(&ctx.cwd, &args.path);
    blocking(move || {
        let fail = |e: std::io::Error| format!("Could not write {}: {e}", args.path);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(fail)?;
        }
        let old_text = std::fs::read(&path)
            .ok()
            .map(|old| String::from_utf8_lossy(&old).into_owned());
        std::fs::write(&path, &args.content).map_err(fail)?;
        let mut output = text_output(format!(
            "Successfully wrote {} bytes to {}",
            args.content.len(),
            args.path
        ));
        output.diff = Some(FileDiff {
            path,
            old_text,
            new_text: args.content,
        });
        Ok(output)
    })
    .await
}
