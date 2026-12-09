//! File and app commands: import/export, settings, help and window commands.

use gpui::App;

use crate::command_schema::{CommandCapability, CommandId, CommandUndoPolicy};
use crate::commands::{CommandOutput, CommandRegistry, CommandSpec, CommandState, ExportKind, OverlayRequest, PaletteRequest};
use crate::platform;

use super::eval_node_only;

const WEBSITE_URL: &str = "https://flowie.org";
const FEEDBACK_EMAIL: &str = "wesleyel@icloud.com";

pub(super) fn register(reg: &mut CommandRegistry) {
    let edit_cap = CommandCapability::TREE_MUTATING | CommandCapability::SCRIPT_SAFE;
    let ui_cap = CommandCapability::UI_ONLY;

    reg.register(CommandSpec {
        id: CommandId::new("file.import"),
        capability: CommandCapability::FILE_IO,
        undo: CommandUndoPolicy::SingleAction,
        evaluate: |_, _, _| CommandState::default(),
        run: |host, _, window, cx| {
            host.trigger_import(window, cx);
            Ok(CommandOutput::Void)
        },
    });

    reg.register(CommandSpec {
        id: CommandId::new("file.insert_image"),
        capability: CommandCapability::FILE_IO | edit_cap,
        undo: CommandUndoPolicy::SingleAction,
        evaluate: eval_node_only,
        run: |host, _, window, cx| {
            host.trigger_insert_image(window, cx);
            Ok(CommandOutput::Void)
        },
    });

    reg.register(CommandSpec {
        id: CommandId::new("file.export_package"),
        capability: CommandCapability::FILE_IO,
        undo: CommandUndoPolicy::None,
        evaluate: |_, _, _| CommandState::default(),
        run: |host, _, window, cx| {
            host.trigger_export_package(window, cx);
            Ok(CommandOutput::Void)
        },
    });

    reg.register(CommandSpec {
        id: CommandId::new("file.export_markdown"),
        capability: CommandCapability::FILE_IO,
        undo: CommandUndoPolicy::None,
        evaluate: |_, _, _| CommandState::default(),
        run: |host, _, window, cx| {
            host.trigger_export(ExportKind::Markdown, window, cx);
            Ok(CommandOutput::Void)
        },
    });

    reg.register(CommandSpec {
        id: CommandId::new("file.export_opml"),
        capability: CommandCapability::FILE_IO,
        undo: CommandUndoPolicy::None,
        evaluate: |_, _, _| CommandState::default(),
        run: |host, _, window, cx| {
            host.trigger_export(ExportKind::Opml, window, cx);
            Ok(CommandOutput::Void)
        },
    });

    reg.register(CommandSpec {
        id: CommandId::new("file.export_text"),
        capability: CommandCapability::FILE_IO,
        undo: CommandUndoPolicy::None,
        evaluate: |_, _, _| CommandState::default(),
        run: |host, _, window, cx| {
            host.trigger_export(ExportKind::Text, window, cx);
            Ok(CommandOutput::Void)
        },
    });

    reg.register(CommandSpec {
        id: CommandId::new("app.tutorial"),
        capability: edit_cap,
        undo: CommandUndoPolicy::SingleAction,
        evaluate: |_, _, _| CommandState::default(),
        run: |host, _, window, cx| {
            host.open_tutorial(window, cx);
            Ok(CommandOutput::Void)
        },
    });

    reg.register(CommandSpec {
        id: CommandId::new("app.feedback"),
        capability: ui_cap,
        undo: CommandUndoPolicy::None,
        evaluate: |_, _, _| CommandState::default(),
        run: |host, _, _, cx| {
            host.open_url(&feedback_url(cx), cx);
            Ok(CommandOutput::Void)
        },
    });

    reg.register(CommandSpec {
        id: CommandId::new("app.privacy"),
        capability: ui_cap,
        undo: CommandUndoPolicy::None,
        evaluate: |_, _, _| CommandState::default(),
        run: |host, _, _, cx| {
            host.open_url(&format!("{WEBSITE_URL}/privacy/"), cx);
            Ok(CommandOutput::Void)
        },
    });

    reg.register(CommandSpec {
        id: CommandId::new("app.terms"),
        capability: ui_cap,
        undo: CommandUndoPolicy::None,
        evaluate: |_, _, _| CommandState::default(),
        run: |host, _, _, cx| {
            host.open_url(&format!("{WEBSITE_URL}/terms/"), cx);
            Ok(CommandOutput::Void)
        },
    });

    reg.register(CommandSpec {
        id: CommandId::new("app.command_palette"),
        capability: ui_cap,
        undo: CommandUndoPolicy::None,
        evaluate: |_, _, _| CommandState::default(),
        run: |host, _, window, cx| {
            host.open_palette(PaletteRequest::Commands, window, cx);
            Ok(CommandOutput::Void)
        },
    });

    reg.register(CommandSpec {
        id: CommandId::new("app.quick_capture"),
        capability: ui_cap,
        undo: CommandUndoPolicy::None,
        evaluate: |_, _, _| CommandState::default(),
        run: |host, _, window, cx| {
            host.open_overlay(OverlayRequest::QuickCapture, window, cx);
            Ok(CommandOutput::Void)
        },
    });

    reg.register(CommandSpec {
        id: CommandId::new("app.check_updates"),
        capability: ui_cap,
        undo: CommandUndoPolicy::None,
        evaluate: |_, _, cx| CommandState {
            enabled: platform::host(cx).capabilities().supports_updates(),
            checked: false,
            label_override: None,
        },
        run: |host, _, window, cx| {
            host.check_for_updates(window, cx);
            Ok(CommandOutput::Void)
        },
    });

    reg.register(CommandSpec {
        id: CommandId::new("app.quit"),
        capability: ui_cap,
        undo: CommandUndoPolicy::None,
        evaluate: |_, _, _| CommandState::default(),
        run: |host, _, window, cx| {
            host.quit(window, cx);
            Ok(CommandOutput::Void)
        },
    });

    reg.register(CommandSpec {
        id: CommandId::new("window.close"),
        capability: ui_cap,
        undo: CommandUndoPolicy::None,
        evaluate: |_, _, _| CommandState::default(),
        run: |_, _, window, _| {
            window.remove_window();
            Ok(CommandOutput::Void)
        },
    });
}

fn feedback_url(cx: &App) -> String {
    let version = env!("CARGO_PKG_VERSION");
    let commit = option_env!("FLOWIE_COMMIT").unwrap_or("dev");
    let os = platform::host(cx).os_version();
    let subject = format!("Flowie {version} feedback");
    let body = format!("\n\n\n--\nFlowie {version} ({commit}), {os}\n");
    format!("mailto:{FEEDBACK_EMAIL}?subject={}&body={}", percent(&subject), percent(&body))
}

fn percent(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => (b as char).to_string(),
            b => format!("%{b:02X}"),
        })
        .collect()
}
