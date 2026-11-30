//! File tools: `read`, `write`, `edit`, `ls`.

mod edit;
mod ls;
mod read;
mod write;

pub use edit::EditTool;
pub use ls::LsTool;
pub use read::ReadTool;
pub use write::WriteTool;

#[cfg(test)]
mod tests {
    use std::fs as stdfs;

    use serde_json::json;

    use super::*;
    use crate::tools::test_support::temp_workspace;
    use crate::tools::{MAX_TOOL_OUTPUT, Tool, ToolContext};

    #[test]
    fn write_then_read_roundtrip_with_line_numbers() {
        let ws = temp_workspace("fs-read");
        let ctx = ToolContext::new(ws.path(), false);
        let args = json!({"path": "notes/a.txt", "content": "one\ntwo\nthree\n"});
        let wrote = WriteTool.run(&args, &ctx);
        assert!(!wrote.is_error, "{}", wrote.content);

        let read = ReadTool.run(&json!({"path": "notes/a.txt"}), &ctx);
        assert!(!read.is_error, "{}", read.content);
        assert!(read.content.contains("     1\tone"));
        assert!(read.content.contains("     3\tthree"));

        let tail = ReadTool.run(
            &json!({"path": "notes/a.txt", "offset": 2, "limit": 5}),
            &ctx,
        );
        assert!(tail.content.contains("     2\ttwo"));
        assert!(!tail.content.contains("one"));
    }

    #[test]
    fn read_reports_missing_files_and_directories() {
        let ws = temp_workspace("fs-read-missing");
        let ctx = ToolContext::new(ws.path(), false);
        let missing = ReadTool.run(&json!({"path": "nope.txt"}), &ctx);
        assert!(missing.is_error);
        let dir = ReadTool.run(&json!({"path": "."}), &ctx);
        assert!(dir.is_error);
        assert!(dir.content.contains("ls tool"));
    }

    #[test]
    fn edit_requires_unique_match_unless_replace_all() {
        let ws = temp_workspace("fs-edit");
        let ctx = ToolContext::new(ws.path(), false);
        WriteTool.run(&json!({"path": "a.txt", "content": "x\nx\ny\n"}), &ctx);

        let ambiguous = EditTool.run(
            &json!({"path": "a.txt", "old_string": "x", "new_string": "z"}),
            &ctx,
        );
        assert!(ambiguous.is_error);
        assert!(ambiguous.content.contains("appears 2 times"));

        let all = EditTool.run(
            &json!({"path": "a.txt", "old_string": "x", "new_string": "z", "replace_all": true}),
            &ctx,
        );
        assert!(!all.is_error, "{}", all.content);
        let read = ReadTool.run(&json!({"path": "a.txt"}), &ctx);
        assert_eq!(read.content.matches("z").count(), 2);
    }

    #[test]
    fn edit_reports_missing_old_string() {
        let ws = temp_workspace("fs-edit-missing");
        let ctx = ToolContext::new(ws.path(), false);
        WriteTool.run(&json!({"path": "a.txt", "content": "hello"}), &ctx);
        let outcome = EditTool.run(
            &json!({"path": "a.txt", "old_string": "absent", "new_string": "x"}),
            &ctx,
        );
        assert!(outcome.is_error);
        assert!(outcome.content.contains("not found"));
    }

    #[test]
    fn ls_marks_directories_and_sorts_them_first() {
        let ws = temp_workspace("fs-ls");
        let ctx = ToolContext::new(ws.path(), false);
        stdfs::create_dir_all(ws.path().join("src")).unwrap();
        WriteTool.run(&json!({"path": "z.txt", "content": "hi"}), &ctx);
        let outcome = LsTool.run(&json!({}), &ctx);
        assert!(!outcome.is_error, "{}", outcome.content);
        let lines: Vec<&str> = outcome.content.lines().collect();
        assert_eq!(lines[0], "src/");
        assert!(lines[1].starts_with("z.txt\t"));
    }

    #[test]
    fn writes_create_parent_directories() {
        let ws = temp_workspace("fs-mkdir");
        let ctx = ToolContext::new(ws.path(), false);
        let outcome = WriteTool.run(
            &json!({"path": "deep/nested/file.rs", "content": "fn main() {}\n"}),
            &ctx,
        );
        assert!(!outcome.is_error, "{}", outcome.content);
        assert!(ws.path().join("deep/nested/file.rs").exists());
    }

    #[test]
    fn read_clips_output_to_max_tool_output() {
        let ws = temp_workspace("fs-read-clip");
        let ctx = ToolContext::new(ws.path(), false);
        let big = (0..1200)
            .map(|i| format!("line {i:04}: {}\n", "a".repeat(60)))
            .collect::<String>();
        stdfs::write(ws.path().join("big.txt"), big).unwrap();

        let outcome = ReadTool.run(&json!({"path": "big.txt"}), &ctx);
        assert!(!outcome.is_error);
        assert!(
            outcome.content.len() <= MAX_TOOL_OUTPUT,
            "len={}",
            outcome.content.len()
        );
        assert!(outcome.content.contains("bytes omitted"));
    }

    #[test]
    fn edit_rejects_non_utf8_files_without_corrupting_them() {
        let ws = temp_workspace("fs-edit-nonutf8");
        let ctx = ToolContext::new(ws.path(), false);
        let original = vec![b'h', b'e', b'l', b'l', b'o', 0xff, 0xfe, b'\n'];
        let path = ws.path().join("latin.txt");
        stdfs::write(&path, &original).unwrap();

        let outcome = EditTool.run(
            &json!({"path": "latin.txt", "old_string": "hello", "new_string": "world"}),
            &ctx,
        );
        assert!(outcome.is_error);
        assert!(
            outcome.content.contains("not valid UTF-8"),
            "{}",
            outcome.content
        );
        assert_eq!(stdfs::read(&path).unwrap(), original);
    }
}
