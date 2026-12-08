//! Which renderer draws the launcher window. Slint's default is FemtoVG on OpenGL; some PCs have a driver or a GPU setup
//! where that window opens and draws nothing (#346), or cannot be made at all. The CPU renderer is the way out: the
//! `--software-renderer` option and `SLINT_BACKEND=winit-software` choose it, and a launcher whose OpenGL window cannot be
//! created starts itself again with it once. Log lines are fixed wording, as the rest of the diagnostics.
use anyhow::{Context, Result, ensure};
use std::process::Command;

/// Set for the launcher started again after its OpenGL window failed: it asks for the CPU renderer and does not retry.
const RETRY: &str = "LONGSHOT_LAUNCHER_SOFTWARE_RETRY";
const OPTION: &str = "--software-renderer";

fn backend_variable() -> Option<String> {
    std::env::var("SLINT_BACKEND")
        .ok()
        .filter(|value| !value.is_empty())
}

fn asked_by_option() -> bool {
    std::env::args_os().skip(1).any(|arg| arg == OPTION)
}

/// Whether the window is drawn by the CPU renderer: asked for by the option or `SLINT_BACKEND`, or the retry.
fn software() -> bool {
    asked_by_option()
        || backend_variable().is_some_and(|value| value.contains("software"))
        || std::env::var_os(RETRY).is_some()
}

/// Arguments that keep the renderer this launcher was asked for in a launcher it starts: the option, when given (the
/// retry's variable is inherited).
pub(crate) fn carried_arguments() -> Vec<std::ffi::OsString> {
    if asked_by_option() {
        vec![OPTION.into()]
    } else {
        Vec::new()
    }
}

/// Before the first window is made: `--software-renderer` and the retry choose the CPU renderer for Slint here;
/// `SLINT_BACKEND` is Slint's own and is left to it.
pub fn choose() {
    if backend_variable().is_some() || !(asked_by_option() || std::env::var_os(RETRY).is_some()) {
        return;
    }
    // (an earlier window of this process, the install chooser, may already have fixed the backend)
    let _ = slint::BackendSelector::new()
        .backend_name("winit".into())
        .renderer_name("software".into())
        .select();
}

/// After the window is made: which renderer the launcher says it has, for a report of a window that shows nothing.
pub fn log_choice() {
    crate::diagnostics::event(if std::env::var_os(RETRY).is_some() {
        "Window: CPU renderer, after the OpenGL window could not be created"
    } else if software() {
        "Window: CPU renderer, as asked"
    } else {
        "Window: default renderer (FemtoVG on OpenGL)"
    });
}

/// Whether a failed window is worth starting again for: OpenGL was the choice, and no retry has been made.
pub fn can_retry() -> bool {
    !software()
}

/// Starts this launcher again with the CPU renderer, with the arguments it has, and waits for it. The caller has let go
/// of the launcher's lock first: the new process takes it.
pub fn restart_in_software() -> Result<()> {
    crate::diagnostics::event(
        "Window: the OpenGL window could not be created, starting again with the CPU renderer",
    );
    let status =
        Command::new(std::env::current_exe().context("The launcher's own file was not found")?)
            .args(std::env::args_os().skip(1))
            .env(RETRY, "1")
            .status()
            .context("The launcher could not start again with the CPU renderer")?;
    ensure!(status.success(), "The launcher stopped with {status}");
    Ok(())
}
