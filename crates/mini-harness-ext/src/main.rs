//! `mini-harness-ext <plugin-id>` runs one official plugin.
//!
//! All official plugins live in the same binary; the kernel starts one process
//! per enabled plugin with the plugin id as the first argument.

fn main() {
    let id = std::env::args().nth(1).unwrap_or_default();
    match id.as_str() {
        "tool-read" => plugin_tool_read::run(),
        "tool-write" => plugin_tool_write::run(),
        "tool-edit" => plugin_tool_edit::run(),
        "tool-bash" => plugin_tool_bash::run(),
        "tool-ls" => plugin_tool_ls::run(),
        "tool-grep" => plugin_tool_grep::run(),
        "tool-find" => plugin_tool_find::run(),
        "ctx-truncate" => plugin_ctx_truncate::run(),
        "ctx-summary" => plugin_ctx_summary::run(),
        "ctx-compress" => plugin_ctx_compress::run(),
        "retry" => plugin_retry::run(),
        "usage" => plugin_usage::run(),
        "permission" => plugin_permission::run(),
        "" => {
            eprintln!("usage: mini-harness-ext <plugin-id>");
            eprintln!("known plugins: tool-read, tool-write, tool-edit, tool-bash, tool-ls, tool-grep, tool-find, ctx-truncate, ctx-summary, ctx-compress, retry, usage, permission");
            std::process::exit(2);
        }
        other => {
            eprintln!("unknown plugin: {other}");
            std::process::exit(2);
        }
    }
}
