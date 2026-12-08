//! The page's actions: each asks the builder, and each change is shown first when it needs the player's yes (an add, an
//! install, an update, a removal, a code warning).
use super::{
    CatalogSource, Dependency, Part, Review, Screen, Section,
    builder::{args, field, name, names, sourced, word},
    mod_import_stage, pick,
    view::{has_code, on, shown_name},
};
use crate::{game, players};
use anyhow::{Context, Result, anyhow, bail, ensure};
use serde_json::Value;
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
};

pub(super) const LONGSHOT_MODS: &str =
    "https://git.magicbean.dev/MagicBeanDev/LongshotMods/raw/branch/main/longshot-repo.json";
const LONGSHOT_MODS_KEY: &str = "/2K8LBF+S7sVughrFqXczP4V4mjrL0HWrbEm++dKliU=";

/// install's, add's, enable's or each import's `code`: the next start builds the mod's code into the game.
fn changes_code(result: &Value) -> bool {
    match result {
        Value::Array(items) => items.iter().any(|i| i["code"] == true),
        other => other["code"] == true,
    }
}

fn identity(root: &Path) -> Result<(PathBuf, PathBuf)> {
    let profile = players::current_dir(root)?;
    let builder = game::mod_command(root)
        .ok()
        .map(|cmd| PathBuf::from(cmd.get_program()))
        .unwrap_or_default();
    Ok((profile, builder))
}

impl Screen {
    fn confirm(&mut self, root: &Path) -> Result<()> {
        let grants = std::mem::take(&mut self.pending_permissions);
        if !grants.is_empty() {
            let approved = (|| {
                let (profile, exe) = self
                    .identity
                    .as_ref()
                    .context("Choose a profile and game first.")?;
                players::ensure_paths_idle(&[profile])?;
                super::trust::approve_all(root, exe, profile, &grants)
            })();
            if let Err(error) = approved {
                // (a refusal leaves the question on the screen: the player can answer it again)
                self.pending_permissions = grants;
                return Err(error);
            }
            return self.after_grants(root);
        }
        let review = self
            .review
            .take()
            .context("Choose an action to review first.")?;
        if !review.local.is_empty() {
            let profile = players::current_dir(root)?;
            // (the zip's unpacked copy, when there is one, is removed with the review once the folders are in)
            return self.add_local_folders(root, &profile, review.local);
        }
        if let Some((path, picked)) = &review.picked {
            // (an import has no plan of the builder's: what the path holds is read again, and must be what was shown)
            let profile = players::current_dir(root)?;
            let again = pick::read(path, &profile).map_err(|p| anyhow!(p.say(&self.words)))?;
            ensure!(
                again == *picked,
                "{}",
                pick::Problem::Changed.say(&self.words)
            );
            if let pick::Found::Import { .. } = &picked.found {
                self.refuse_existing(&profile, &review.imports, None, &review.overwrites)?;
            }
        }
        if let Some((query, approved)) = &review.preview {
            ensure!(
                self.run(root, query)?.0 == *approved,
                "The mod or its dependencies changed. Review it again before continuing."
            );
        }
        self.overwriting = !review.overwrites.is_empty();
        self.change(root, &review.args)?;
        self.note_origin(root, &review);
        if matches!(
            review.args.first().and_then(|arg| arg.to_str()),
            Some("add" | "install" | "update" | "import")
        ) {
            self.review_pending_permissions(root)?;
            self.accept_shown(root, &review.accepts)?;
        }
        Ok(())
    }

    /// After a confirmed install or removal: where its mods came from remembered (a GameBanana download), or forgotten (a
    /// removal, or a mod replaced from a file). (one that cannot be written is no failure of the install: the mod shows
    /// as one from a file)
    pub(super) fn note_origin(&mut self, root: &Path, review: &Review) {
        let Some((profile, _)) = self.identity.clone() else {
            return;
        };
        let written = match (&review.origin, review.args.first().and_then(|a| a.to_str())) {
            (Some(pending), Some("add" | "import")) => {
                super::online::keep_picture(root, &pending.origin, pending.picture.as_ref());
                super::origin::remember(root, &profile, &review.ids, &pending.origin)
            }
            (None, Some("add" | "import" | "remove")) => {
                super::origin::forget(root, &profile, &review.ids)
            }
            _ => return,
        };
        if let Err(error) = written {
            eprintln!("could not keep where a mod came from: {error:#}");
        }
        self.load_origins(root);
    }

    /// The code warnings the confirmed review showed, accepted with it (one question per install); any other mod's
    /// stays asked. A refusal leaves every question that is still open on the screen.
    fn accept_shown(&mut self, root: &Path, shown: &[super::trust::Shown]) -> Result<()> {
        let (accepted, rest): (Vec<_>, Vec<_>) = std::mem::take(&mut self.pending_permissions)
            .into_iter()
            .partition(|grant| shown.iter().any(|s| grant.shown_in(s)));
        if accepted.is_empty() {
            self.pending_permissions = rest;
            return Ok(());
        }
        let (profile, exe) = self
            .identity
            .clone()
            .context("Choose a profile and game first.")?;
        if let Err(error) = accepted
            .iter()
            .try_for_each(|grant| grant.approve(root, &exe, &profile))
        {
            // (what is still open is asked as before: the builder's own list, else every question taken)
            self.pending_permissions = super::trust::pending(root, &exe, &profile)
                .unwrap_or_else(|_| accepted.into_iter().chain(rest).collect());
            return Err(error);
        }
        self.pending_permissions = rest;
        self.after_grants(root)
    }

    /// After a grant: Installed's rows say it (Discover keeps its catalog, with the profile's mods read again).
    fn after_grants(&mut self, root: &Path) -> Result<()> {
        if self.section == Section::Discover {
            let (own, _) = self.run(root, &args(&["installed"]))?;
            self.profile_mods = own["mods"].as_array().cloned().unwrap_or_default();
            return Ok(());
        }
        self.reload_keeping_selection(root, Section::Installed)
    }

    /// A switch the command is about to change: the mod's switch as the page last read it (Installed's rows, or the
    /// profile's mods when the page is Discover) differs from the one asked for.
    pub(super) fn note_switch(&mut self, id: &str, enabling: bool) {
        let was = self
            .rows
            .iter()
            .chain(&self.profile_mods)
            .find(|row| row["id"] == id && row["on"].is_boolean())
            .and_then(|row| row["on"].as_bool());
        if was.is_some_and(|on| on != enabling) && !self.changed_switch.iter().any(|k| k == id) {
            self.changed_switch.push(id.to_owned());
        }
    }

    /// Whether `command` may run while the game plays: what changes the profile's list and the mod store, where an
    /// installed version's files are kept, and no file the game may have open. A mod's own folder in the profile
    /// replaced or deleted waits for the game to close, as does a launcher without the builder's mod tools.
    pub(super) fn while_playing(&self, command: &[OsString]) -> bool {
        let word = |at: usize| command.get(at).and_then(|arg| arg.to_str());
        !self.basic
            && match word(0) {
                Some("install" | "update" | "order") => true,
                Some("add") => !command.iter().any(|arg| arg == "--replace"),
                // (an import from outside the profile writes only new folders: its review refused a name the profile
                // has, and the confirm checks it again)
                Some("import") => word(1).is_some_and(|path| {
                    let path = Path::new(path);
                    path.is_absolute()
                        && self
                            .identity
                            .as_ref()
                            .is_none_or(|(profile, _)| !path.starts_with(profile))
                }),
                Some("remove") => self.rows.iter().chain(&self.profile_mods).any(|row| {
                    Some(field(row, "id")) == word(1) && !field(row, "source").is_empty()
                }),
                _ => false,
            }
    }

    fn change(&mut self, root: &Path, command: &[OsString]) -> Result<()> {
        let code_pending = std::mem::take(&mut self.code_pending);
        let overwriting = std::mem::take(&mut self.overwriting);
        let action = command.first().and_then(|arg| arg.to_str());
        // (an import over the profile's own mods replaces folders the game may have open)
        if !overwriting && self.while_playing(command) {
            // (the builder writes the list under the profile's edit lock, the running game takes it in and loads it at
            // its next start)
        } else if matches!(
            action,
            Some("add" | "import" | "install" | "update" | "remove")
        ) {
            // (only what uses this profile stands in the way: not a builder at work somewhere else)
            let (profile, _) = self
                .identity
                .as_ref()
                .context("Choose a profile and game first.")?;
            players::ensure_paths_idle(&[profile])?;
        } else if !matches!(action, Some("enable" | "disable" | "source")) {
            // (switches change while the game runs, #318; the sources' list is the builder's cache, not the game's)
            players::ensure_idle()?;
        }
        if matches!(action, Some("install" | "update" | "source")) {
            let settings = crate::home::settings(root)?;
            crate::mod_store::ensure(
                &crate::home::work(root, &settings).join("longshot-builder"),
                &crate::home::data_folder(root, &settings),
            )?;
        }
        // (the builder's own notes repeat what the review said: the page says only what the player must know)
        let (result, _) = self.run(root, command)?;
        // (a repository's result is shown as its card, built from the builder's fields, not from its text)
        self.added_source.clear();
        if action == Some("source") && command.get(1).and_then(|w| w.to_str()) == Some("add") {
            let url = command.get(2).and_then(|w| w.to_str()).unwrap_or("");
            let url = if field(&result, "url").is_empty() {
                url
            } else {
                field(&result, "url")
            };
            if !field(&result, "key").is_empty() {
                self.source_keys
                    .insert(url.to_owned(), field(&result, "key").to_owned());
            }
            if result["added"] == true {
                self.added_source = url.to_owned();
            }
        }
        if matches!(action, Some("enable" | "disable"))
            && let Some(id) = command.get(1).and_then(|id| id.to_str())
        {
            self.note_switch(id, action == Some("enable"));
        }
        // (only after the builder said yes: a refused command changes no code)
        if code_pending || changes_code(&result) {
            self.code_changed = true;
        }
        let section = match self.section {
            Section::Sources | Section::Discover => self.section,
            _ => Section::Installed,
        };
        self.reload_keeping_selection(root, section)?;
        if !self.added_source.is_empty()
            && let Some(index) = self
                .rows
                .iter()
                .position(|r| field(r, "url") == self.added_source)
        {
            self.select(index);
        }
        if result["grants_dropped"] == true {
            let dropped = self.words.t(
                "What you allowed the installed one is not kept: the game asks again when you turn it on.",
            );
            // (a failure the reload found stays a failure, and this follows it)
            if self.failed && !self.message.is_empty() {
                self.message.push('\n');
                self.message.push_str(&dropped);
            } else {
                self.message = dropped;
                self.failed = false;
            }
        }
        Ok(())
    }

    fn review_pending_permissions(&mut self, root: &Path) -> Result<()> {
        let (profile, exe) = self
            .identity
            .as_ref()
            .context("Choose a profile and game first.")?;
        self.pending_permissions = super::trust::pending(root, exe, profile)?;
        Ok(())
    }

    fn add_local_folders(
        &mut self,
        root: &Path,
        profile: &Path,
        imports: Vec<super::local::Import>,
    ) -> Result<()> {
        players::ensure_paths_idle(&[profile])?;
        let code = imports.iter().any(super::local::Import::has_code);
        for import in &imports {
            import.apply(profile)?;
        }
        self.load(root, Section::Installed)?;
        if code {
            self.review_pending_permissions(root)?;
        }
        Ok(())
    }

    /// An import's mods (each one's slug and name) whose id or folder the profile already has, refused: `import` would
    /// write over that mod (unless it is one an update `overwrites`).
    fn refuse_existing(
        &self,
        profile: &Path,
        mods: &[(String, String)],
        installed: Option<&Value>,
        overwrites: &[String],
    ) -> Result<()> {
        let listed = installed
            .and_then(|doc| doc["mods"].as_array())
            .into_iter()
            .flatten();
        let known: Vec<&Value> = self
            .rows
            .iter()
            .chain(&self.profile_mods)
            .chain(listed)
            .collect();
        for (slug, name) in mods {
            let id = format!("local/{slug}");
            if overwrites.contains(&id) {
                continue;
            }
            let folder = profile.join("mods").join(format!("local~{slug}"));
            let taken = std::fs::symlink_metadata(&folder).is_ok()
                || known.iter().any(|r| r["id"] == id.as_str());
            ensure!(
                !taken,
                "{}",
                pick::Problem::Exists(name.clone()).say(&self.words)
            );
        }
        Ok(())
    }

    /// The review's sections: what it is, the mods it holds and their parts, what happens, what it asks for.
    fn add_parts(
        &self,
        what: String,
        holds: Vec<String>,
        happens: &[String],
        asks: Vec<String>,
    ) -> Vec<Part> {
        let w = &self.words;
        let mut parts = vec![Part::new(w.t("WHAT IT IS"), "text", vec![what])];
        if !holds.is_empty() {
            parts.push(Part::new(w.t("IT HOLDS"), "list", holds));
        }
        parts.push(Part::new(w.t("WHAT HAPPENS"), "list", happens.to_vec()));
        if !asks.is_empty() {
            parts.push(Part::new(w.t("IT ASKS FOR"), "list", asks));
        }
        parts
    }

    /// A mod chosen with Add: what it holds read first (a Longshot mod is `add`ed, emulator mods `import`ed, or a
    /// launcher without mod tools copies them in), then the same review before anything is written.
    fn add(&mut self, root: &Path, path: PathBuf) -> Result<()> {
        ensure!(path.is_absolute(), "Choose a local mod file or folder.");
        self.review = None;
        let profile = players::current_dir(root)?;
        self.review_mod_path(root, &profile, &path, &[])
    }

    /// A download reviewed as a file of the player's is; `replacing`, the installed mods (id and name) it updates.
    pub(super) fn review_online_download(
        &mut self,
        root: &Path,
        path: PathBuf,
        download: tempfile::TempDir,
        replacing: &[(String, String)],
    ) -> Result<()> {
        let current = identity(root)?;
        ensure!(
            self.identity.as_ref() == Some(&current),
            "The active profile or game version changed. Select the mod again."
        );
        self.review_mod_path(root, &current.0, &path, replacing)?;
        if let Some(review) = &mut self.review {
            review.download = Some(download);
        }
        Ok(())
    }

    fn review_mod_path(
        &mut self,
        root: &Path,
        profile: &Path,
        path: &Path,
        replacing: &[(String, String)],
    ) -> Result<()> {
        let (picked, scratch) = if let Some(archive) = pick::StagedArchive::for_path(path) {
            let stage = mod_import_stage(root)?;
            let picked = archive
                .unpack(path, profile, stage.path())
                .map_err(|p| anyhow!(p.say(&self.words)))?;
            (picked, Some(stage))
        } else {
            let picked = pick::read(path, profile).map_err(|p| anyhow!(p.say(&self.words)))?;
            (picked, None)
        };
        self.review_pick(root, profile, picked, replacing)?;
        if let (Some(review), Some(stage)) = (&mut self.review, scratch) {
            review.scratch = Some(stage);
        }
        Ok(())
    }

    fn review_pick(
        &mut self,
        root: &Path,
        profile: &Path,
        picked: pick::Picked,
        replacing: &[(String, String)],
    ) -> Result<()> {
        match picked.found.clone() {
            pick::Found::Add { path, kind } => self.review_add(root, path, kind, &picked.shown),
            pick::Found::Import { .. } => {
                if !self.basic {
                    match self.run(root, &args(&["installed"])) {
                        Ok((installed, _)) => {
                            return self.review_import(profile, picked, &installed, replacing);
                        }
                        Err(error) if error.is::<super::builder::MissingTools>() => {
                            self.basic = true;
                        }
                        Err(error) => return Err(error),
                    }
                }
                self.review_basic_import(root, profile, &picked)
            }
        }
    }

    fn review_add(
        &mut self,
        root: &Path,
        path: PathBuf,
        kind: pick::Kind,
        shown: &str,
    ) -> Result<()> {
        let w = self.words.clone();
        let no_tools = || anyhow!(pick::Problem::NoTools(shown.to_owned()).say(&w));
        if self.basic {
            return Err(no_tools());
        }
        let mut command = args(&["add"]);
        command.push(path.into_os_string());
        let mut preview = command.clone();
        preview.push("--plan".into());
        let plan = match self.run(root, &preview) {
            Ok((plan, _)) => plan,
            Err(error) if error.is::<super::builder::MissingTools>() => {
                self.basic = true;
                return Err(no_tools());
            }
            Err(error) => return Err(error),
        };
        let id = word(field(&plan, "id"))?;
        let mut review = Review {
            subject: id.to_owned(),
            ids: vec![id.to_owned()],
            ..Default::default()
        };
        let mut happens = Vec::new();
        let replaces = plan["replaces"] == true;
        if replaces {
            command.push("--replace".into());
            review.title = w.f("Replace {0}?", &[id]);
            happens.push(if plan["same_content"] == true {
                w.f("{0} is installed with the same files.", &[id])
            } else {
                w.f(
                    "{0} is installed. Replace it with {1} from this file?",
                    &[id, field(&plan, "version")],
                )
            });
            happens.push(w.t("It is not from the mod portal. It would read what the installed one saved (its settings and its data): replace it only if you trust where it came from."));
            happens.push(w.t("What you allowed the installed one is not kept: the game asks again when you turn it on."));
            happens.push(w.t(
                "It waits for the game to close: the game may have the installed one's files open.",
            ));
            review.keep = w.t("Keep the installed one");
            review.go = w.t("Replace it");
        } else {
            review.title = w.f("Add {0}?", &[id]);
            if !field(&plan, "version").is_empty() {
                review.subtitle = super::words::clean(&format!("v{}", field(&plan, "version")));
            }
            happens.push(w.t("Nothing is installed until you confirm."));
            review.go = w.t("Add");
        }
        let code = plan["code"] == true;
        if code {
            happens.push(w.t("It changes the game's code: the next start builds it."));
        }
        let perms = names(&plan["permissions"]);
        let asks: Vec<String> = perms
            .iter()
            .map(|p| w.permission(p, &self.permissions))
            .collect();
        if perms.is_empty() && !replaces {
            happens.push(w.t("Asks for no permission."));
        }
        let what = match kind {
            pick::Kind::Package => w.t("A Longshot mod file (.lsmod)."),
            pick::Kind::Folder => w.t("A Longshot mod folder (with mod.toml)."),
            pick::Kind::Zip => w.t("A Longshot mod in a zip (with mod.toml)."),
        };
        review.parts = self.add_parts(what, Vec::new(), &happens, asks);
        // (its code accepted with this confirm, the warning said here: never a replacement's, which asks again)
        if code && !replaces {
            self.accept_code(&mut review, id, field(&plan, "sha256"), &perms);
        }
        review.preview = Some((preview, plan));
        review.args = command;
        self.review = Some(review);
        Ok(())
    }

    /// The game's warning for a mod with code of its own in the review that installs it, whose confirm accepts that
    /// code too (one question per install).
    fn accept_code(&self, review: &mut Review, id: &str, sha256: &str, permissions: &[&str]) {
        let w = &self.words;
        let name = if review.subject.is_empty() {
            id
        } else {
            review.subject.as_str()
        };
        let warning = Part::new(
            w.t("THE GAME'S WARNING"),
            "text",
            vec![w.f(
                "{0} brings code of its own: it changes the game's code, with full access to the running game. Install it only if you trust where it comes from: confirming accepts its code, and the game asks again whenever that code changes.",
                &[name],
            )],
        );
        review.parts.insert(1.min(review.parts.len()), warning);
        review.accepts.push(super::trust::Shown {
            id: id.to_owned(),
            sha256: sha256.to_owned(),
            permissions: permissions.iter().map(|p| (*p).to_owned()).collect(),
            imported: false,
        });
    }

    /// The review of emulator-layout mods: one, or several imported together.
    fn import_review(&self, mods: &[Listed], shown: &str) -> Review {
        let w = &self.words;
        let count = mods.len().to_string();
        // (only the folders that are there: most mods have romfs alone)
        let folders = ["romfs", "exefs"]
            .into_iter()
            .filter(|f| mods.iter().any(|m| m.parts.contains(f)))
            .collect::<Vec<_>>()
            .join(", ");
        let (title, subject, what) = match mods {
            [one] => (
                w.f("Import {0}?", &[&one.name]),
                one.name.clone(),
                w.f(
                    "An emulator mod ({0}). It becomes a Longshot mod in this profile.",
                    &[&folders],
                ),
            ),
            _ => (
                w.f("Import {0} mods?", &[&count]),
                shown.to_owned(),
                w.f(
                    "{0} emulator mods ({1}). Each becomes a Longshot mod in this profile.",
                    &[&count, &folders],
                ),
            ),
        };
        let holds: Vec<String> = mods
            .iter()
            .map(|m| super::words::clean(&format!("{}  ·  {}", m.name, m.parts.join(", "))))
            .collect();
        let code = mods.iter().any(|m| m.parts.contains(&"exefs"));
        let mut happens = vec![w.t("Nothing is installed until you confirm.")];
        if code {
            happens.push(w.t("It changes the game's code: the next start builds it."));
        }
        if mods.iter().any(|m| m.cheats) {
            happens.push(w.t("Its cheats are left out: Longshot does not run cheats."));
        }
        let asks = if code {
            vec![w.permission("exefs", &self.permissions)]
        } else {
            happens.push(w.t("Asks for no permission."));
            Vec::new()
        };
        let mut parts = self.add_parts(what, holds, &happens, asks);
        // (the files the import does not take, said before it, not after: only romfs and exefs become the mod)
        let left: Vec<String> = mods
            .iter()
            .filter(|m| !m.left_out.is_empty())
            .map(|m| {
                const SHOWN: usize = 6;
                let mut names: Vec<String> = m.left_out.iter().take(SHOWN).cloned().collect();
                if m.left_out.len() > SHOWN {
                    names.push(w.f("and {0} more", &[&(m.left_out.len() - SHOWN).to_string()]));
                }
                let names = names.join(", ");
                super::words::clean(&if mods.len() == 1 {
                    names
                } else {
                    format!("{}  ·  {names}", m.name)
                })
            })
            .collect();
        if !left.is_empty() {
            parts.insert(2.min(parts.len()), Part::new(w.t("LEFT OUT"), "list", left));
        }
        Review {
            title,
            subject,
            parts,
            go: w.t("Import"),
            ..Default::default()
        }
    }

    /// `import <path>` reviewed: the builder's import has no plan, so the launcher's reading of the path is the plan,
    /// read again at confirm.
    fn review_import(
        &mut self,
        profile: &Path,
        picked: pick::Picked,
        installed: &Value,
        replacing: &[(String, String)],
    ) -> Result<()> {
        let pick::Found::Import { path, mods, .. } = &picked.found else {
            bail!("Choose a mod to add.");
        };
        // (each mod as it is written: its slug and name; an update of one mod keeps the installed one's name, so its id)
        let mut targets: Vec<(String, String)> = mods
            .iter()
            .map(|m| (m.slug.clone(), m.name.clone()))
            .collect();
        if let ([target], [(id, name)]) = (targets.as_mut_slice(), replacing) {
            let slug = super::stable::slug(name);
            if id.strip_prefix("local/") == Some(slug.as_str()) {
                *target = (slug, name.clone());
            }
        }
        let overwrites: Vec<String> = targets
            .iter()
            .map(|(slug, _)| format!("local/{slug}"))
            .filter(|id| replacing.iter().any(|(own, _)| own == id))
            .collect();
        self.refuse_existing(profile, &targets, Some(installed), &overwrites)?;
        let mut command = args(&["import"]);
        command.push(path.clone().into_os_string());
        if let [(_, name)] = targets.as_slice() {
            // (the name the player sees: a zip's or the chosen folder's, not a title id's; `=` keeps it one word)
            command.push(format!("--name={name}").into());
        }
        let listed: Vec<_> = mods
            .iter()
            .zip(&targets)
            .map(|(emu, (_, name))| Listed {
                name: name.clone(),
                ..Listed::of(emu)
            })
            .collect();
        let mut review = self.import_review(&listed, &picked.shown);
        // (an emulator mod's exefs is code: its review says so, and its confirm accepts it, one question per import.
        // Never a replacement's, as with `add`: an update, a GameBanana one too, asks again.
        // The builder's import reports no content hash, so the grant is matched by its new `local/` id alone: what is
        // imported is the path read again at confirm and found as reviewed (its stamp), which leaves only the moment
        // between that reading and the builder's own; for a download that path is the launcher's private staging.)
        for (_, (slug, _)) in mods
            .iter()
            .zip(&targets)
            .filter(|(m, _)| m.exefs)
            .filter(|(_, (slug, _))| !overwrites.contains(&format!("local/{slug}")))
        {
            self.accept_code(&mut review, &format!("local/{slug}"), "", &["exefs"]);
            if let Some(shown) = review.accepts.last_mut() {
                shown.imported = true;
            }
        }
        if !overwrites.is_empty() {
            let happens = self.words.t("WHAT HAPPENS");
            if let Some(part) = review.parts.iter_mut().find(|p| p.label == happens) {
                part.lines.push(self.words.t(
                    "It waits for the game to close: the game may have the installed one's files open.",
                ));
            }
        }
        review.ids = targets
            .iter()
            .map(|(slug, _)| format!("local/{slug}"))
            .collect();
        review.imports = targets;
        review.overwrites = overwrites;
        review.args = command;
        review.picked = Some((path.clone(), picked.clone()));
        self.review = Some(review);
        Ok(())
    }

    /// Without the builder's mod tools: the folders copied in by the launcher (a zip unpacked into the cache first).
    fn review_basic_import(
        &mut self,
        root: &Path,
        profile: &Path,
        picked: &pick::Picked,
    ) -> Result<()> {
        let w = self.words.clone();
        let pick::Found::Import { path, zip, mods } = &picked.found else {
            bail!("Choose a mod to add.");
        };
        let scratch = if *zip {
            let dir = mod_import_stage(root)?;
            pick::unpack(path, dir.path()).map_err(|p| anyhow!(p.say(&w)))?;
            Some(dir)
        } else {
            None
        };
        let base = scratch.as_ref().map_or(path.as_path(), |d| d.path());
        let mut local = Vec::new();
        let mut folders = std::collections::BTreeSet::new();
        for emu in mods {
            let slug = super::stable::slug(&emu.name);
            let dest = profile.join("mods").join(format!("local~{slug}"));
            ensure!(
                std::fs::symlink_metadata(&dest).is_err(),
                "{}",
                pick::Problem::Exists(emu.name.clone()).say(&w)
            );
            ensure!(
                folders.insert(slug),
                "{}",
                pick::Problem::SameName(picked.shown.clone(), emu.name.clone()).say(&w)
            );
            let source = if emu.rel.is_empty() {
                base.to_owned()
            } else {
                base.join(&emu.rel)
            };
            local.push(super::local::review(profile, &source, Some(&emu.name))?);
        }
        let listed: Vec<_> = mods.iter().map(Listed::of).collect();
        let mut review = self.import_review(&listed, &picked.shown);
        review.local = local;
        review.scratch = scratch;
        self.review = Some(review);
        Ok(())
    }

    /// A loose folder of the profile's own `mods`, imported in place by a launcher without the builder's mod tools.
    fn review_loose(&mut self, root: &Path, folder: &Path) -> Result<()> {
        let profile = players::current_dir(root)?;
        let import = super::local::review(&profile, folder, None)?;
        let listed = [Listed {
            name: import.name().to_owned(),
            parts: import.parts(),
            cheats: false,
            left_out: Vec::new(),
        }];
        let mut review = self.import_review(&listed, import.name());
        review.local = vec![import];
        self.review = Some(review);
        Ok(())
    }
    fn install(&mut self, root: &Path, row: &Value, updating: bool) -> Result<()> {
        let w = self.words.clone();
        let version = if updating {
            &row["update"]["version"]
        } else {
            &row["latest"]["version"]
        };
        let version = word(
            version
                .as_str()
                .context("This mod has no release to install.")?,
        )?;
        let (detail, _) = self.run(root, &sourced("details", row)?)?;
        let release = detail["versions"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|r| r["version"] == version)
            .context("The selected release has disappeared.")?;
        ensure!(
            release["withdrawn"] != true,
            "{}",
            w.t("Withdrawn: never installed, updated to or taken as a dependency.")
        );
        // (#284's review: an update is pinned to the reviewed release and its plan, like an install)
        let mut command = sourced(if updating { "update" } else { "install" }, row)?;
        command.extend(args(&["--version", version]));
        let hash = word(field(release, "sha256"))?;
        command.extend(args(&["--sha256", hash]));
        let mut preview = command.clone();
        preview.push("--plan".into());
        let (plan, _) = self.run(root, &preview)?;
        let missing = plan["missing"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|d| {
                let what = format!("{} {}", field(d, "id"), field(d, "range"));
                match d["why"].as_str() {
                    Some(why) => format!("{}: {why}", what.trim()),
                    None => what.trim().to_owned(),
                }
            })
            .collect::<Vec<_>>();
        ensure!(
            missing.is_empty(),
            "{}",
            w.f("No source has what it needs: {0}.", &[&missing.join(", ")])
        );
        ensure!(
            plan["plan"].is_array(),
            "The builder did not return an installation plan."
        );
        let mut parts = self.release_parts(release);
        let installs: Vec<String> = plan["plan"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|step| {
                let mut line = super::words::clean(&format!(
                    "{}  v{}",
                    field(step, "id"),
                    field(step, "version")
                ));
                if let Some(by) = step["needed_by"].as_str() {
                    line.push_str(&format!("  ·  {}", w.f("needed by {0}", &[by])));
                }
                line
            })
            .collect();
        if !installs.is_empty() {
            parts.insert(
                1.min(parts.len()),
                Part::new(w.t("IT INSTALLS"), "list", installs),
            );
        }
        let mut review = Review {
            title: if updating {
                w.f("Update {0}?", &[name(row)])
            } else {
                w.f("Install {0}?", &[name(row)])
            },
            subject: name(row).to_owned(),
            subtitle: super::words::clean(&if updating {
                format!("v{} → v{version}", field(row, "version"))
            } else {
                format!("v{version}")
            }),
            parts,
            preview: Some((preview, plan)),
            args: command,
            go: if updating {
                w.t("Update")
            } else {
                w.t("Install")
            },
            ..Default::default()
        };
        // (a release whose permissions are of the unsafe tier brings code: its warning is said here, and this confirm
        // accepts that release's code)
        if release["unsafe"] == true {
            self.accept_code(
                &mut review,
                field(row, "id"),
                hash,
                &names(&release["permissions"]),
            );
        }
        self.review = Some(review);
        Ok(())
    }

    fn add_source(&mut self, root: &Path, entry: &str) -> Result<()> {
        let w = self.words.clone();
        let url = word(entry.trim())?;
        ensure!(
            url.starts_with("https://"),
            "Enter an HTTPS repository address."
        );
        let mut command = args(&["source", "add", url]);
        let (found, _) = self.run(root, &command)?;
        let key = field(&found, "key");
        if !key.is_empty() {
            self.source_keys.insert(url.to_owned(), key.to_owned());
        }
        command.push("--yes".into());
        if !key.is_empty() {
            command.extend(args(&["--accept-key", word(key)?]));
        }
        let mods = names(&found["mods"]);
        let host = super::view::host(url);
        self.review = Some(Review {
            title: w.f("Add {0}?", &[name(&found)]),
            subject: name(&found).to_owned(),
            args: command,
            go: w.t("Add this source"),
            source: Some(super::SourceFound {
                host: host.to_owned(),
                mods: mods.iter().map(|m| (*m).to_owned()).collect(),
                key: key.to_owned(),
            }),
            ..Default::default()
        });
        Ok(())
    }

    fn discover(&mut self, root: &Path, first_visit: bool) -> Result<()> {
        let settings = crate::home::settings(root)?;
        self.gamebanana_enabled = settings["gameBananaEnabled"] == true;
        if self.catalog_source == CatalogSource::GameBanana && !self.gamebanana_enabled {
            self.catalog_source = CatalogSource::All;
        }
        self.load(root, Section::Discover)?;
        self.choosing_default_sources =
            first_visit && !self.basic && settings["modSourcesChosen"] != true;
        if self.choosing_default_sources {
            self.online = None;
        } else {
            self.load_online();
        }
        Ok(())
    }

    fn set_default_sources(&mut self, root: &Path, longshot: bool, gamebanana: bool) -> Result<()> {
        ensure!(
            self.choosing_default_sources,
            "Open Add mods to choose the default sources."
        );
        let (sources, _) = self.run(root, &args(&["source", "list"]))?;
        let has_longshot = sources
            .as_array()
            .context("The builder returned an unreadable repository list.")?
            .iter()
            .any(|source| field(source, "url") == LONGSHOT_MODS);
        if longshot != has_longshot {
            let command = if longshot {
                args(&[
                    "source",
                    "add",
                    LONGSHOT_MODS,
                    "--yes",
                    "--accept-key",
                    LONGSHOT_MODS_KEY,
                ])
            } else {
                args(&["source", "remove", LONGSHOT_MODS])
            };
            self.change(root, &command)?;
        }
        crate::home::patch_settings(
            root,
            &serde_json::json!({
                "modSourcesChosen": true,
                "gameBananaEnabled": gamebanana,
            }),
        )?;
        self.discover(root, false)
    }

    /// The repositories in a new order, the one at `from` moved to place `to` (the dialog's drag, its keys, or ↑ ↓):
    /// `source order` with every address. The order decides a clash: the first repository that offers a mod is used.
    pub(super) fn move_source(&mut self, root: &Path, from: usize, to: usize) -> Result<()> {
        ensure!(
            self.section == Section::Sources,
            "Open the repositories to change their order."
        );
        let mut urls = self
            .rows
            .iter()
            .map(|r| word(field(r, "url")).map(OsString::from))
            .collect::<Result<Vec<_>>>()?;
        if !super::reorder::moved(&mut urls, from, to) {
            return Ok(());
        }
        let mut command = args(&["source", "order"]);
        command.extend(urls);
        self.change(root, &command)?;
        self.select(to.min(self.rows.len().saturating_sub(1)));
        Ok(())
    }

    fn source_action(&mut self, root: &Path, action: &str, row: &Value) -> Result<()> {
        let url = word(field(row, "url"))?;
        match action {
            "up" | "down" => {
                let index = self.selection;
                let target = if action == "up" {
                    index.checked_sub(1)
                } else {
                    index.checked_add(1)
                }
                .filter(|i| *i < self.rows.len())
                .context("The repository is already at the end of the list.")?;
                self.move_source(root, index, target)?;
            }
            "refresh-source" => return self.change(root, &args(&["source", "refresh", url])),
            "remove-source" => self.review = Some(self.review_remove_source(row, url)),
            _ => bail!("Choose a repository action."),
        }
        Ok(())
    }

    /// Removing a repository, said as the builder does it (`source remove`): the list is forgotten and its mods leave
    /// Discover; mods installed from it stay and keep working, with no updates; and since a build fetches a missing mod
    /// again only from its own repository, one whose files leave the cache stops the build until it is back.
    pub(super) fn review_remove_source(&self, row: &Value, url: &str) -> Review {
        let w = &self.words;
        let host = super::view::host(url);
        Review {
            title: w.f("Remove {0}?", &[name(row)]),
            subject: name(row).to_owned(),
            subtitle: super::words::clean(host),
            args: args(&["source", "remove", url]),
            go: w.t("Remove repository"),
            parts: vec![
                Part::new(
                    w.t("WHAT HAPPENS"),
                    "list",
                    vec![
                        w.t("Its mods leave Discover, and the launcher stops reading its list."),
                        w.t("Mods you installed from it stay installed and keep working, but get no more updates."),
                        w.t("If their files are ever cleared from the cache, a build stops until you add this repository again or uninstall them."),
                    ],
                ),
                Part::new(w.t("ADDRESS"), "mono", vec![url.to_owned()]),
                Part::new(
                    String::new(),
                    "note",
                    vec![w.t("You can add it again later with this address.")],
                ),
            ],
            ..Default::default()
        }
    }

    /// The game's warning for a mod whose code waits for the player's Accept (`installed`'s `warning`), then
    /// `allow <id> --yes --sha256 <the hash the warning was shown for>`.
    fn review_code(&mut self, root: &Path, row: &Value) -> Result<()> {
        let w = self.words.clone();
        let (profile, exe) = self
            .identity
            .as_ref()
            .context("Choose a profile and game first.")?;
        // (#284's grant: allow --sha256 binds the whole mod's content, which the builder checks again)
        let grant = super::trust::BuilderGrant::from_row(root, exe, profile, row)?;
        let command = grant.command();
        let hash = command
            .get(4)
            .and_then(|h| h.to_str())
            .unwrap_or_default()
            .to_owned();
        let unsafe_required = names(&row["trust"]["unsafe"]["required"]);
        let shown = shown_name(row);
        self.review = Some(Review {
            subject: shown.to_owned(),
            title: if row["native"] == true {
                w.f("{0} brings native code", &[shown])
            } else if row["manifest"]["sites"].is_object()
                || row["manifest"]["sites"] == true
                || row["manifest"]["sites"].is_string()
                || row["manifest"]["sites"].is_array()
            {
                w.f("{0} hooks the game's code", &[shown])
            } else {
                w.f("{0} changes the game's code", &[shown])
            },
            parts: {
                let mut parts = vec![Part::new(
                    w.t("THE GAME'S WARNING"),
                    "text",
                    vec![field(row, "warning").to_owned()],
                )];
                if !unsafe_required.is_empty() {
                    parts.push(Part::new(
                        w.t("IT ASKS FOR"),
                        "list",
                        unsafe_required
                            .iter()
                            .map(|p| w.permission(p, &self.permissions))
                            .collect(),
                    ));
                }
                parts.push(Part::new(
                    w.t("CONTENT SHA-256"),
                    "mono",
                    vec![hash.clone()],
                ));
                parts
            },
            args: command,
            keep: w.t("Keep it off"),
            go: w.t("Accept"),
            ..Default::default()
        });
        Ok(())
    }

    /// What removing a mod would do, said first: this profile's list, and the mods of it whose manifest lists it among
    /// their dependencies. Its settings and saved data are kept. A built-in mod is never removed.
    fn review_remove(&mut self, row: &Value) -> Result<()> {
        let others = self.rows.clone();
        self.review_remove_among(row, &others)
    }

    /// Discover's Uninstall: the profile's own reading of the mod (`installed`), then Remove's review.
    fn uninstall(&mut self, root: &Path, id: &str) -> Result<()> {
        let (installed, _) = self.run(root, &args(&["installed"]))?;
        let mods = installed["mods"].as_array().cloned().unwrap_or_default();
        let row = mods
            .iter()
            .find(|m| m["id"] == id)
            .cloned()
            .context("This mod is no longer in the profile: refresh the page.")?;
        self.review_remove_among(&row, &mods)
    }

    fn review_remove_among(&mut self, row: &Value, rows: &[Value]) -> Result<()> {
        let w = self.words.clone();
        let id = field(row, "id");
        ensure!(
            row["system"] != true,
            "{}",
            w.f("{0} ships with Longshot: it cannot be removed.", &[id])
        );
        let mut said = Vec::new();
        if row["kind"] == "manual" || row["in_profile"] == false {
            said.push(w.t("Its folder is deleted from the mods folder."));
        }
        let profile = w.t("this list");
        if row["in_profile"] == true && row["on"] == true {
            said.push(w.f(
                "It is on in these profiles, which lose it: {0}.",
                &[&profile],
            ));
        } else if row["in_profile"] == true {
            said.push(w.f("These profiles list it, off: {0}.", &[&profile]));
        }
        let (mut needs, mut optional) = (Vec::new(), Vec::new());
        for other in rows {
            if other["id"] == id {
                continue;
            }
            if let Some(dep) = other["manifest"]["dependencies"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|d| d["id"] == id && d["kind"] != "incompatible")
            {
                let list = if matches!(field(dep, "kind"), "required" | "unordered") {
                    &mut needs
                } else {
                    &mut optional
                };
                list.push(field(other, "id"));
            }
        }
        if !needs.is_empty() {
            said.push(w.f(
                "These mods need it and will not load without it: {0}.",
                &[&needs.join(", ")],
            ));
        }
        if !optional.is_empty() {
            said.push(w.f(
                "These mods use it when it is there and run without it: {0}.",
                &[&optional.join(", ")],
            ));
        }
        said.push(w.t("Its settings and saved data are kept: installing it again finds them."));
        // (a mod of the profile's list by its id; a folder of mods/ the list has no entry of, by its path)
        let target = if row["in_profile"] == false {
            word(
                row["path"]
                    .as_str()
                    .or(row["folder"].as_str())
                    .filter(|p| !p.is_empty())
                    .context("This folder has no path to remove.")?,
            )?
        } else {
            word(id)?
        };
        self.review = Some(Review {
            subject: shown_name(row).to_owned(),
            title: w.f(
                "Remove {0}?",
                &[if id.is_empty() { shown_name(row) } else { id }],
            ),
            parts: vec![Part::new(w.t("WHAT HAPPENS"), "list", said)],
            ids: vec![id.to_owned()],
            args: args(&["remove", target]),
            keep: w.t("Keep it"),
            go: w.t("Remove"),
            ..Default::default()
        });
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn act_remove(&mut self, index: usize) -> Result<()> {
        let row = self.rows[index].clone();
        self.review_remove(&row)
    }

    /// Mods switched on by the builder (`enable`), one after another, then the page again.
    /// (only `enable`: switches change while the game runs, as #318 allows)
    fn switch_on(&mut self, root: &Path, ids: &[String]) -> Result<()> {
        let mut failure = None;
        for id in ids {
            let enabled = word(id).and_then(|id| self.run(root, &args(&["enable", id])));
            match enabled {
                Ok((result, _)) => {
                    self.note_switch(id, true);
                    if changes_code(&result) {
                        self.code_changed = true;
                    }
                }
                Err(error) => {
                    failure = Some(error);
                    break;
                }
            }
        }
        // (the mods already switched on show, whether or not a later one was refused)
        self.reload_keeping_selection(root, Section::Installed)?;
        failure.map_or(Ok(()), Err)
    }

    pub(super) fn act(
        &mut self,
        root: &Path,
        action: &str,
        entry: &str,
        path: Option<PathBuf>,
    ) -> Result<()> {
        if action != "disk-refresh" {
            // (a change on disk does not take what the player is reading from the screen)
            self.message.clear();
            self.failed = false;
        }
        if action == "folder" {
            let dir = players::current_dir(root)?.join("mods");
            std::fs::create_dir_all(&dir)?;
            open::that_detached(dir)?;
            return Ok(());
        }
        let identity = identity(root)?;
        if self.identity.as_ref() != Some(&identity) {
            *self = Self {
                identity: Some(identity),
                words: std::mem::take(&mut self.words),
                ..Default::default()
            };
            if !matches!(
                action,
                "installed" | "disk-refresh" | "discover" | "add" | "sources"
            ) {
                self.load(root, Section::Installed)?;
                bail!("The active profile or game version changed. Select the mod again.")
            }
        }
        if action == "disk-refresh" && !self.plain_installed() {
            // (a change on disk must not take a review, a page or a permission question from the player)
            return Ok(());
        }
        if action != "confirm" && action != "disk-refresh" {
            self.pending_permissions.clear();
            self.review = None;
        }
        match action {
            "disk-refresh" => return self.reload_keeping_selection(root, Section::Installed),
            "installed" => {
                self.online = None;
                self.choosing_default_sources = false;
                return self.load(root, Section::Installed);
            }
            "close-sheet" => {
                if let CatalogSource::Repository(url) = &self.catalog_source
                    && self.section == Section::Sources
                    && !self.rows.iter().any(|row| field(row, "url") == url)
                {
                    self.catalog_source = CatalogSource::All;
                }
                return self.discover(root, false);
            }
            "discover" | "search" => {
                self.query = if action == "search" {
                    entry.to_owned()
                } else {
                    self.catalog_source = CatalogSource::All;
                    String::new()
                };
                return self.discover(root, action == "discover");
            }
            "default-sources" => {
                return self.set_default_sources(
                    root,
                    matches!(entry, "both" | "longshot"),
                    matches!(entry, "both" | "gamebanana"),
                );
            }
            "browse-source" => {
                ensure!(self.section == Section::Discover, "Open Add mods first.");
                let index: usize = entry.parse()?;
                self.catalog_source = self
                    .catalog_sources()
                    .into_iter()
                    .nth(index)
                    .context("Choose a mod source first.")?
                    .0;
                return self.discover(root, false);
            }
            "browse-sort" => return self.sort_online(entry.parse()?),
            "gamebanana-enable" | "gamebanana-disable" => {
                ensure!(
                    self.section == Section::Sources,
                    "Open Manage repositories to change GameBanana."
                );
                let enabled = action == "gamebanana-enable";
                crate::home::patch_settings(
                    root,
                    &serde_json::json!({"gameBananaEnabled": enabled}),
                )?;
                self.gamebanana_enabled = enabled;
                if !enabled {
                    self.online = None;
                }
                return Ok(());
            }
            "sources" => return self.load(root, Section::Sources),
            "confirm" => {
                let downloaded = self.review.as_ref().is_some_and(|r| r.download.is_some());
                self.confirm(root)?;
                if downloaded && self.message.is_empty() {
                    self.message = self.words.t("Installed");
                }
                return Ok(());
            }
            "cancel" => return Ok(()),
            "back-to-list" => {
                self.showing_settings = false;
                return Ok(());
            }
            "add" => return self.add(root, path.context("Choose a mod to add.")?),
            "add-source" => return self.add_source(root, entry),
            _ if action.starts_with("online-") => return self.online_action(root, action, entry),
            _ => (),
        }
        let row = self
            .rows
            .get(self.selection)
            .context("Choose a mod first.")?
            .clone();
        if self.basic && self.section == Section::Installed {
            match action {
                "toggle" | "import" if row["loose"] == true => {
                    return self.review_loose(root, Path::new(field(&row, "folder")));
                }
                "toggle" => {
                    let folder = row["folder"]
                        .as_str()
                        .context("This mod has no profile folder.")?;
                    super::local::set_switch(
                        &players::current_dir(root)?,
                        Path::new(folder),
                        row["on"] == false,
                    )?;
                    self.changed_switch.push(field(&row, "id").to_owned());
                    let index = self.selection;
                    self.load(root, Section::Installed)?;
                    if index < self.rows.len() {
                        self.select(index);
                    }
                    return Ok(());
                }
                _ => bail!("This action needs the builder's full mod tools."),
            }
        }
        if self.section == Section::Sources {
            return self.source_action(root, action, &row);
        }
        // (on Discover, an installed mod's switch, settings and order are the profile's own reading of it)
        let row = match self.installed_row(&row) {
            Some(own)
                if self.section == Section::Discover && matches!(action, "toggle" | "settings") =>
            {
                own.clone()
            }
            _ => row,
        };
        let id = word(field(&row, "id"))?;
        match action {
            "toggle" => {
                if super::view::always_on(&row) {
                    bail!(self.words.t("This built-in mod is required: it stays on."));
                }
                if !on(&row) && row["trust"]["asks"] == true {
                    return self.review_code(root, &row);
                }
                self.code_pending = has_code(&row);
                return self.change(
                    root,
                    &args(&[
                        if row["on"] == true {
                            "disable"
                        } else {
                            "enable"
                        },
                        id,
                    ]),
                );
            }
            "up" | "down" => {
                ensure!(
                    row["system"] != true,
                    "{}",
                    self.words
                        .t("Built-in mods load first and keep their place.")
                );
                self.code_pending = has_code(&row);
                return self.change(
                    root,
                    &args(&["order", id, if action == "up" { "--up" } else { "--down" }]),
                );
            }
            "remove" if self.section == Section::Discover => return self.uninstall(root, id),
            "remove" => self.review_remove(&row)?,
            // (a mod from GameBanana: its update is GameBanana's, unless a repository has one)
            "update" if !row["update"]["version"].is_string() && self.origins.contains_key(id) => {
                return self.update_from_gamebanana(root, id);
            }
            "install" | "update" => return self.install(root, &row, action == "update"),
            "unpin" => return self.change(root, &args(&["unpin", id])),
            "settings" => {
                if self.showing_settings {
                    self.showing_settings = false;
                    return Ok(());
                }
                return self.load_settings(root);
            }
            "fix-dependency" => {
                match self
                    .dependency
                    .take()
                    .context("Select a mod with an unmet dependency.")?
                {
                    Dependency::Enable(ids) => return self.switch_on(root, &ids),
                    Dependency::Find(name) => {
                        self.query = word(&name)?.to_owned();
                        return self.load(root, Section::Discover);
                    }
                }
            }
            // (a mod that is on but whose code waits for its warning again)
            "allow" => return self.review_code(root, &row),
            _ => bail!("Unrecognized mod action."),
        }
        Ok(())
    }
}

/// An emulator mod as its review lists it: its name, its parts, whether it has cheats, and what it leaves out.
struct Listed {
    name: String,
    parts: Vec<&'static str>,
    cheats: bool,
    left_out: Vec<String>,
}

impl Listed {
    fn of(emu: &pick::Emu) -> Self {
        let mut parts = Vec::new();
        if emu.romfs {
            parts.push("romfs");
        }
        if emu.exefs {
            parts.push("exefs");
        }
        Self {
            name: emu.name.clone(),
            parts,
            cheats: emu.cheats,
            left_out: emu.left_out.clone(),
        }
    }
}
