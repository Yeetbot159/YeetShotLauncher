//! Settings › Launcher: make this installed launcher portable, or install this portable copy. The
//! files are copied in the background, then the launcher must restart from its new place.
use crate::{
    MainWindow, Preferences, RelocateStage,
    folders::relocate::{self, Cancel, Relocation, Target},
    i18n,
};
use slint::ComponentHandle;
use std::{
    cell::RefCell,
    path::Path,
    rc::Rc,
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

pub(super) fn refresh(ui: &MainWindow, root: &Path) {
    let way = match relocate::available(root) {
        Some(Target::Portable) => "portable",
        Some(Target::Installed) => "install",
        None => "",
    };
    ui.global::<Preferences>().set_relocation(way.into());
}

pub(super) fn bind(ui: &MainWindow, root: &Path) {
    let p = ui.global::<Preferences>();
    let pending = Rc::new(RefCell::new(None::<Relocation>));
    // The running move's: a new one for each move.
    let cancel = Rc::new(RefCell::new(Arc::new(Cancel::default())));

    let (weak, home, prepared) = (ui.as_weak(), root.to_owned(), pending.clone());
    p.on_relocate(move || {
        let Some(ui) = weak.upgrade() else { return };
        if super::folders::busy(&ui) {
            ui.set_notice(
                i18n::now("Wait for the current operation to finish, and close the game, before moving the launcher.")
                    .into(),
            );
            return;
        }
        let Some(target) = relocate::available(&home) else {
            return;
        };
        let folder = match target {
            Target::Portable => {
                let picker = rfd::FileDialog::new()
                    .set_title(i18n::now("Choose a folder for the portable launcher"));
                let Some(folder) = picker.pick_folder() else {
                    return;
                };
                Some(folder)
            }
            Target::Installed => None,
        };
        match Relocation::prepare(&home, target, folder.as_deref()) {
            Ok(plan) => {
                let p = ui.global::<Preferences>();
                p.set_relocate_to(plan.destination().to_string_lossy().as_ref().into());
                p.set_relocate_progress(0.);
                p.set_relocate_detail("".into());
                *prepared.borrow_mut() = Some(plan);
                p.set_relocate_stage(RelocateStage::Review);
            }
            Err(error) => ui.set_notice(format!("{error:#}").into()),
        }
    });

    let (weak, prepared, token) = (ui.as_weak(), pending.clone(), cancel.clone());
    p.on_cancel_relocate(move || {
        let Some(ui) = weak.upgrade() else { return };
        let p = ui.global::<Preferences>();
        match p.get_relocate_stage() {
            RelocateStage::Review => {
                prepared.borrow_mut().take();
                p.set_relocate_stage(RelocateStage::Idle);
            }
            // Once the move has committed it goes on to its restart: the click is ignored.
            RelocateStage::Copying if token.borrow().cancel() => {
                p.set_relocate_stage(RelocateStage::Cancelling);
            }
            _ => {}
        }
    });

    let weak = ui.as_weak();
    p.on_apply_relocate(move || {
        let Some(ui) = weak.upgrade() else { return };
        let Some(plan) = pending.borrow_mut().take() else {
            return;
        };
        ui.global::<Preferences>()
            .set_relocate_stage(RelocateStage::Copying);
        let token = Arc::new(Cancel::default());
        *cancel.borrow_mut() = token.clone();
        let weak = ui.as_weak();
        thread::spawn(move || {
            let mut shown: Option<Instant> = None;
            let progress = weak.clone();
            let result = plan.apply(&token, |copied, total| {
                if shown.is_some_and(|at| at.elapsed() < Duration::from_millis(100))
                    && copied < total
                {
                    return;
                }
                shown = Some(Instant::now());
                let fraction = if total == 0 {
                    1.
                } else {
                    copied as f32 / total as f32
                };
                let detail = i18n::now("{0} of {1} copied")
                    .replace("{0}", &crate::storage::format_size(copied))
                    .replace("{1}", &crate::storage::format_size(total));
                let _ = progress.upgrade_in_event_loop(move |ui| {
                    let p = ui.global::<Preferences>();
                    p.set_relocate_progress(fraction);
                    p.set_relocate_detail(detail.into());
                });
            });
            let (program, args) = plan.restart();
            let _ = weak.upgrade_in_event_loop(move |ui| {
                let p = ui.global::<Preferences>();
                match result {
                    Ok(()) => {
                        // From now on, however this launcher closes, the moved one starts.
                        crate::update::restart_into(program, args);
                        p.set_relocate_stage(RelocateStage::Done);
                    }
                    Err(error) => {
                        p.set_relocate_stage(RelocateStage::Idle);
                        ui.set_notice(format!("{error:#}").into());
                    }
                }
            });
        });
    });

    p.on_restart_relocated(|| {
        let _ = slint::quit_event_loop();
    });
}
