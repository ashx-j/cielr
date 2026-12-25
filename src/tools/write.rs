//! `write`: a whole file, with missing parent folders created.

use serde::{Deserialize, Serialize};

use super::{
    FileDiff, Private, ToolContext, ToolOutput, blocking, refuse_special, resolve, text_output,
};

#[derive(Deserialize, Serialize, Debug, Clone)]
pub struct Args {
    pub path: String,
    pub content: String,
}

pub async fn run(args: Args, ctx: &ToolContext) -> Result<ToolOutput, String> {
    let path = resolve(&ctx.cwd, &args.path);
    let private = Private::of(ctx);
    blocking(move || {
        let fail = |e: std::io::Error| format!("Could not write {}: {e}", args.path);
        private.check(&path, &args.path)?;
        refuse_special(&path, &args.path)?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(fail)?;
        }
        let old_text = std::fs::read(&path).ok().map(|old| {
            String::from_utf8(old)
                .unwrap_or_else(|old| String::from_utf8_lossy(old.as_bytes()).into_owned())
        });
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

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use serde_json::json;

    use crate::tools::test_support::{Scratch, call, run_test, text};

    #[test]
    fn write_creates_folders_replaces_a_file_and_returns_the_diff() {
        run_test(Duration::from_secs(10), async {
            let scratch = Scratch::new();
            let ctx = scratch.context();
            let path = scratch.path("new/dir/a.txt");

            let out = call(
                "write",
                json!({"path": "new/dir/a.txt", "content": "one\n"}),
                &ctx,
            )
            .await;
            assert!(!out.is_error, "{}", text(&out));
            assert_eq!(text(&out), "Successfully wrote 4 bytes to new/dir/a.txt");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "one\n");
            let diff = out.diff.unwrap();
            assert_eq!((diff.path, diff.old_text), (path.clone(), None));

            let out = call(
                "write",
                json!({"path": "new/dir/a.txt", "content": "two"}),
                &ctx,
            )
            .await;
            assert_eq!(text(&out), "Successfully wrote 3 bytes to new/dir/a.txt");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "two");
            let diff = out.diff.unwrap();
            assert_eq!(diff.old_text.as_deref(), Some("one\n"));
            assert_eq!(diff.new_text, "two");
        });
    }
}
