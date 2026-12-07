//! Ferry's window: a step-by-step wizard for moving to a new PC.

#![windows_subsystem = "windows"]

mod app;
mod pages;
mod shell;
mod tree;

use ferry_core::infrastructure::log;
use slint::ComponentHandle;

slint::include_modules!();

fn main() {
    log::initialize("app");
    log::info(format!("Ferry {} starting", ferry_core::infrastructure::system_info::app_version()));
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        log::error(format!("Panic: {info}"));
        default_hook(info);
    }));

    let window = match AppWindow::new() {
        Ok(window) => window,
        Err(e) => {
            log::error(format!("Could not open the window: {e}"));
            shell::error(&format!("Ferry could not open its window: {e}"));
            return;
        }
    };
    window.global::<Theme>().set_icon_font(shell::icon_font().into());
    wire(&window);
    app::install(&window);

    window.window().on_close_requested(|| {
        let working = app::with(|s| s.is_working()).unwrap_or(false);
        if working && !shell::confirm(pages::CLOSE_QUESTION, "Stop the migration?") {
            return slint::CloseRequestResponse::KeepWindowShown;
        }
        slint::CloseRequestResponse::HideWindow
    });

    if let Err(e) = window.run() {
        log::error(format!("The window stopped unexpectedly: {e}"));
    }
    drop(window);
    app::shutdown();
    log::info("Ferry closed");
}

/// Runs `f` on the next turn of the event loop. Buttons that can open a message box or file dialog use it: pressed
/// through UI Automation (Narrator, other screen readers), their handler runs inside the accessibility request, and a
/// dialog opened there stays invisible while the window behind it is disabled.
fn soon(f: fn()) -> impl Fn() + 'static {
    move || slint::Timer::single_shot(std::time::Duration::ZERO, f)
}

/// Connects every button and box in the UI to the code that handles it.
fn wire(window: &AppWindow) {
    let w = window.global::<Wizard>();
    w.on_back(soon(pages::back));
    w.on_next(soon(pages::next));
    w.on_stop(soon(pages::stop));
    w.on_restart_as_admin(soon(pages::restart_as_admin));
    w.on_open_log(|| {
        if let Some(path) = log::file_path() {
            shell::open(&path);
        }
    });
    w.on_choose(|name| slint::Timer::single_shot(std::time::Duration::ZERO, move || pages::choose(&name)));
    w.on_set_flag(|name, value| {
        app::with(|s| s.set_flag(&name, value));
    });
    w.on_set_text(|name, value| {
        app::with(|s| s.set_text(&name, &value));
    });
    w.on_pick_peer(|index| {
        app::with(|s| s.pick_peer(index));
    });
    w.on_tree_check(|node| {
        app::with(|s| s.tree_check(node));
    });
    w.on_tree_expand(|node| {
        app::with(|s| s.tree_expand(node));
    });
    w.on_tree_mode(|node, mode| {
        app::with(|s| s.tree_mode(node, mode));
    });
    w.on_preset(|name| {
        app::with(|s| s.preset(&name));
    });
    w.on_add_folder(soon(pages::add_folders));
    w.on_save_plan(soon(pages::save_plan));
    w.on_browse(soon(pages::browse));
    w.on_user_picked(|row, option| {
        app::with(|s| s.user_picked(row, option));
    });
    w.on_conflict_picked(|index| {
        app::with(|s| s.conflict_picked(index));
    });
    w.on_folder_edited(|row, text| {
        app::with(|s| s.folder_edited(row, &text));
    });
    w.on_close_running_apps(soon(pages::close_running_apps));
    w.on_undo_picked(|index| {
        app::with(|s| s.undo_picked(index));
    });
    w.on_discard(soon(pages::discard));
}
