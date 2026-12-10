//! What the page shows of the builder's documents: each row, the selected mod's lines, and the list's notes. Every fact is
//! the builder's (`installed`, `resolve`, `search`, `details`, `permissions`); only the words are the launcher's.
use super::{
    CatalogSource, Dependency, Part, Screen, Section,
    builder::{args, field, name, names, word},
};
use crate::{MainWindow, ModRow, Mods, RepoCard};
use anyhow::{Context, Result};
use serde_json::Value;
use slint::{ComponentHandle, ModelRc};
use std::{ffi::OsString, path::Path};

/// Its name: the manifest's, else its folder's (an owner in front, `local/FastText`, left out).
pub(super) fn shown_name(row: &Value) -> &str {
    if let Some(name) = row["manifest"]["name"].as_str().filter(|s| !s.is_empty()) {
        return name;
    }
    let all = name(row);
    all.rsplit('/').next().unwrap_or(all)
}

/// The first letters of a name's first two words, in capitals.
pub(super) fn initials(name: &str) -> String {
    name.split(|c: char| !c.is_alphanumeric())
        .filter_map(|w| w.chars().next())
        .take(2)
        .collect::<String>()
        .to_uppercase()
}

/// On at the next start: switched on, and its code not waiting for its warning.
pub(super) fn on(row: &Value) -> bool {
    row["on"] == true && row["trust"]["asks"] != true
}

/// A mod that asks to load last (its manifest's `order`): the builder keeps it below the others.
pub(super) fn loads_last(row: &Value) -> bool {
    field(&row["manifest"], "order") == "last"
}

/// A built-in mod: Longshot's own, accepted and granted what it lists (the builder's `native` and `build.code` of
/// `system` say how it ships, not a risk the player takes).
fn builtin(row: &Value) -> bool {
    row["system"] == true
}

/// A built-in mod the game always loads: the builder's `required` (or a manifest whose switch is "always"). The launcher
/// keeps no list of its own.
pub(super) fn always_on(row: &Value) -> bool {
    builtin(row)
        && (row["required"] == true || field(&row["manifest"]["switch"], "enabled") == "always")
}

fn native(row: &Value) -> bool {
    row["native"] == true && !builtin(row)
}

fn unsafe_tier(row: &Value) -> bool {
    !builtin(row) && !names(&row["trust"]["unsafe"]["required"]).is_empty()
        || native(row)
        || is_sites(&row["manifest"]["sites"])
}

fn is_sites(sites: &Value) -> bool {
    match sites {
        Value::Bool(b) => *b,
        Value::Object(_) | Value::Array(_) | Value::String(_) => true,
        _ => false,
    }
}

pub(super) fn has_code(row: &Value) -> bool {
    !builtin(row) && row["code_hash"].is_string()
        || row["build"]["code"].as_str().is_some_and(|c| c != "none")
}

fn count(value: &Value) -> u64 {
    value.as_u64().unwrap_or(0)
}

fn required(dep: &Value) -> bool {
    matches!(field(dep, "kind"), "required" | "unordered")
}

impl Screen {
    /// The profile's own reading of a row's mod: the row itself on Installed, `installed`'s entry on Discover.
    pub(super) fn installed_row<'a>(&'a self, row: &'a Value) -> Option<&'a Value> {
        match self.section {
            Section::Installed if !row.is_null() => Some(row),
            Section::Discover => self
                .profile_mods
                .iter()
                .find(|m| m["id"] == row["id"] && !row["id"].is_null()),
            _ => None,
        }
    }

    pub(super) fn selected(&self) -> &Value {
        self.rows.get(self.selection).unwrap_or(&Value::Null)
    }

    /// A line saying what a mod is, for the row.
    fn describe(&self, row: &Value) -> String {
        let m = &row["manifest"];
        let c = &row["content"];
        let key = if native(row) {
            "Brings native code that the build compiles into the game."
        } else if is_sites(&m["sites"]) {
            "Hooks into the game's own code."
        } else if m["exports"].as_array().is_some_and(|e| !e.is_empty()) {
            "A library other mods build on."
        } else if m["runtime"].is_string() {
            "A script the game runs, with the permissions you give it."
        } else if count(&c["exefs_patches"]) > 0 || count(&c["modules"]) > 0 {
            "Changes the game's code. A build puts it into the game."
        } else if count(&c["romfs_files"]) > 0 || c["romfs_more"] == true {
            "Replaces or adds to the game's files."
        } else if count(&c["cheats"]) > 0 {
            "Cheats made for an emulator."
        } else {
            return String::new();
        };
        self.words.t(key)
    }

    /// Its kinds, one name each: Script, Library, Files, Code patch, Code module, Cheats, Unsafe.
    fn chips(&self, row: &Value) -> Vec<String> {
        let w = &self.words;
        let m = &row["manifest"];
        let c = &row["content"];
        let mut chips = Vec::new();
        if m["runtime"].is_string() {
            chips.push(w.t("Script"));
        }
        if m["exports"].as_array().is_some_and(|e| !e.is_empty()) {
            chips.push(w.t("Library"));
        }
        if count(&c["romfs_files"]) > 0 || c["romfs_more"] == true {
            chips.push(w.t("Files"));
        }
        if count(&c["exefs_patches"]) > 0 {
            chips.push(w.t("Code patch"));
        }
        if count(&c["modules"]) > 0 {
            chips.push(w.t("Code module"));
        }
        if count(&c["cheats"]) > 0 {
            chips.push(w.t("Cheats"));
        }
        chips
    }

    /// Whether the selected mod, one of the player's own, can take the place `to`: another of theirs, on its side of the
    /// line between the mods that load last and the others.
    pub(super) fn can_move(&self, to: Option<usize>) -> bool {
        let row = self.selected();
        !row.is_null()
            && !builtin(row)
            && to
                .and_then(|i| self.rows.get(i))
                .is_some_and(|other| !builtin(other) && loads_last(other) == loads_last(row))
    }

    /// Its safety tag: Built in (Longshot's own), Unsafe (the unsafe tier, hook sites, native code), else none.
    fn safety(&self, row: &Value) -> String {
        let w = &self.words;
        if builtin(row) {
            w.t("Built in")
        } else if unsafe_tier(row) {
            w.t("Unsafe")
        } else {
            String::new()
        }
    }

    /// What the player has to act on about an installed mod, a short line each (none: nothing to do): why it will not
    /// load or does not work, and what it waits for. The side card's status, and the row's problem.
    pub(super) fn status(&self, row: &Value) -> Vec<String> {
        let w = &self.words;
        let mut lines = Vec::new();
        let id = field(row, "id");
        let state = field(row, "state");
        if state == "missing" {
            lines.push(
                w.t("Its files are not there: install it again, or remove it from this profile."),
            );
        }
        let problem = &row["manifest_problem"];
        if let Some(bad) = problem["text"].as_str() {
            let at = field(problem, "field");
            let said = if at.is_empty() {
                bad.to_owned()
            } else {
                format!("{at}: {bad}")
            };
            lines.push(w.f(
                "Its mod.json cannot be read ({0}), so it is a local mod by its folder's name.",
                &[&said],
            ));
        }
        if row["trust"]["asks"] == true {
            lines.push(w.t("Off until you accept its warning."));
        }
        let missing = names(&row["trust"]["unsafe"]["missing"]);
        if !missing.is_empty() {
            lines.push(w.f(
                "It needs what you have not granted: {0}.",
                &[&missing.join(", ")],
            ));
        }
        let build = &row["build"];
        if count(&build["exefs"]["bad"]) > 0 {
            lines.push(
                build["exefs"]["note"]
                    .as_str()
                    .map_or_else(|| w.t("A code patch cannot be applied."), str::to_owned),
            );
        }
        if state == "broken" && problem["text"].is_null() && !field(row, "why").is_empty() {
            lines.push(field(row, "why").to_owned());
        }
        if on(row) {
            // (code that waits for a build is said as what applies it, not as the resolver's reason)
            let waits = build["needs_build"] == true || count(&build["exefs"]["waiting"]) > 0;
            if waits {
                lines.push(w.t("Waiting for a rebuild: Update on the home page applies it."));
            } else if let Some(off) = self.off_of(id) {
                lines.push(w.f("It will not load: {0}", &[field(off, "text")]));
            }
            for need in self.needs_of(id) {
                let dep = &need["dep"];
                if field(dep, "id").starts_with("system/")
                    && !required(dep)
                    && field(need, "state") != "loads"
                {
                    lines.push(w.f(
                        "It runs without {0}, which does not run: its calls to it are refused (not-running).",
                        &[field(dep, "id")],
                    ));
                }
            }
        } else if row["trust"]["asks"] != true && count(&build["exefs"]["built"]) > 0 {
            lines.push(w.t("Its code stays in the game until it is built again."));
        }
        let other = count(&build["exefs"]["other"]) as usize;
        if other > 0 {
            lines.push(w.p(
                other,
                "1 code patch is for another version of the game.",
                "{0} code patches are for another version of the game.",
                &[],
            ));
        }
        if field(build, "code") == "left" && !field(build, "held").is_empty() {
            lines.push(field(build, "held").to_owned());
        }
        if builtin(row) && !always_on(row) && row["on"] != true {
            let by: Vec<&str> = self.resolution["needs"]
                .as_object()
                .into_iter()
                .flatten()
                .filter(|(_, needs)| {
                    needs
                        .as_array()
                        .into_iter()
                        .flatten()
                        .any(|n| n["dep"]["id"] == id && required(&n["dep"]))
                })
                .map(|(k, _)| k.as_str())
                .collect();
            if !by.is_empty() {
                lines.push(w.f(
                    "Needed by {0}, which will not load while it is off.",
                    &[&by.join(", ")],
                ));
            }
        }
        lines
    }

    pub(super) fn off_of(&self, id: &str) -> Option<&Value> {
        self.resolution["off"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|o| o["id"] == id)
    }

    pub(super) fn needs_of(&self, id: &str) -> Vec<&Value> {
        self.resolution["needs"][id]
            .as_array()
            .into_iter()
            .flatten()
            .collect()
    }

    /// A row of Discover.
    pub(super) fn description(&self, row: &Value, section: Section) -> String {
        let w = &self.words;
        let mut lines: Vec<String> = Vec::new();
        let mut add = |text: String| {
            if !text.is_empty() {
                lines.push(text);
            }
        };
        add(field(row, "summary").to_owned());
        if section == Section::Discover {
            {
                let url = field(row, "source");
                let source = self
                    .source_names
                    .iter()
                    .find(|(u, _)| u == url)
                    .map_or(url, |(_, n)| n.as_str());
                add(if row["from_repo"] == false {
                    w.f("From {0}, not from a repo", &[source])
                } else if !source.is_empty() {
                    w.f("From {0}", &[source])
                } else {
                    String::new()
                });
                let others = names(&row["clash"]);
                if !others.is_empty() {
                    add(w.f(
                        "Also offered by {0}: your source order takes this one.",
                        &[&others.join(", ")],
                    ));
                }
                if row["replaces_game_files"] == true {
                    add(w.t("Replaces game files"));
                }
                if let Some(v) = row["installed"].as_str() {
                    add(w.f("Installed: {0}", &[v]));
                }
                add(row["licence"]
                    .as_str()
                    .map_or_else(|| w.t("no licence stated"), str::to_owned));
            }
        }
        lines.join("\n\n")
    }

    /// A release's sections: what it asks for in the permissions' words, what it needs, its licence.
    pub(super) fn release_parts(&self, release: &Value) -> Vec<Part> {
        let w = &self.words;
        let mut parts = Vec::new();
        let permissions = names(&release["permissions"]);
        parts.push(if permissions.is_empty() {
            Part::new(
                w.t("IT ASKS FOR"),
                "text",
                vec![w.t("Asks for no permission.")],
            )
        } else {
            let mut all = permissions.clone();
            all.sort_by_key(|p| !p.starts_with("net"));
            Part::new(
                w.t("IT ASKS FOR"),
                "list",
                all.iter()
                    .map(|p| upper_first(&w.permission(p, &self.permissions)))
                    .collect(),
            )
        });
        let needs = names(&release["dependencies"]);
        if !needs.is_empty() {
            parts.push(Part::new(
                w.t("IT NEEDS"),
                "list",
                needs.iter().map(|d| (*d).to_owned()).collect(),
            ));
        }
        let mut notes = Vec::new();
        if release["fits"] == false {
            notes.push(w.t("Does not run on this version of the game."));
        }
        if release["withdrawn"] == true {
            notes.push(w.t("Withdrawn: never installed, updated to or taken as a dependency."));
        }
        if !notes.is_empty() {
            parts.push(Part::new(w.t("NOTE"), "text", notes));
        }
        if let Some(licence) = release["licence"].as_str() {
            parts.push(Part::new(w.t("LICENCE"), "chips", vec![licence.to_owned()]));
        }
        parts
    }

    /// A Discover row's sections for the side panel.
    pub(super) fn discover_parts(&self, row: &Value) -> Vec<Part> {
        let w = &self.words;
        let mut parts = Vec::new();
        if let Some(about) = about(&[row]) {
            parts.push(Part::new(w.t("ABOUT"), "text", vec![about]));
        }
        let url = field(row, "source");
        if !url.is_empty() {
            let from = self
                .source_names
                .iter()
                .find(|(u, _)| u == url)
                .map_or(url, |(_, n)| n.as_str());
            let mut lines = vec![from.to_owned()];
            let clash = names(&row["clash"]);
            if !clash.is_empty() {
                lines.push(w.f(
                    "Also offered by {0}: your source order takes this one.",
                    &[&clash.join(", ")],
                ));
            }
            parts.push(Part::new(w.t("FROM"), "text", lines));
        }
        let mut notes = Vec::new();
        if row["replaces_game_files"] == true {
            notes.push(w.t("Replaces game files"));
        }
        if let Some(v) = row["installed"].as_str() {
            notes.push(w.f("Installed: {0}", &[v]));
        }
        if !notes.is_empty() {
            parts.push(Part::new(w.t("NOTE"), "text", notes));
        }
        parts.extend(self.source_link(source_code(row)));
        if let Some(licence) = row["licence"].as_str() {
            parts.push(Part::new(w.t("LICENCE"), "chips", vec![licence.to_owned()]));
        }
        parts
    }

    /// An installed mod's side card under its name: what to act on (a short status), what it is (its own description, else
    /// its GameBanana page's), what it asks for, then a muted note of the rest, where its source is and its licence.
    pub(super) fn installed_parts(&self, row: &Value) -> Vec<Part> {
        let w = &self.words;
        let mut parts = Vec::new();
        let status = self.status(row);
        if !status.is_empty() {
            parts.push(Part::new(String::new(), "status", status));
        }
        let origin = self.origin_of(row);
        if let Some(about) = about(&[&row["manifest"], row]) {
            parts.push(Part::new(w.t("ABOUT"), "text", vec![about]));
        } else if let Some(origin) = origin.filter(|o| !o.description.is_empty()) {
            parts.push(Part::document(w.t("ABOUT"), &origin.description));
        }
        let mut asks = names(&row["manifest"]["permissions"]["required"]);
        if !asks.is_empty() {
            asks.sort_by_key(|p| !p.starts_with("net"));
            // (each as a chip: its first sentence; a risk it states is the Unsafe tag's)
            let chips = asks
                .iter()
                .map(|p| {
                    let said = w.permission(p, &self.permissions);
                    upper_first(said.split(". ").next().unwrap_or(&said))
                })
                .collect();
            parts.push(Part::new(w.t("IT ASKS FOR"), "tags", chips));
        }
        let mut notes = Vec::new();
        if always_on(row) {
            notes.push(w.t("Required: always on."));
        } else if builtin(row) && field(row, "state") != "broken" && !field(row, "why").is_empty() {
            notes.push(field(row, "why").to_owned());
        }
        let reads = names(&row["manifest"]["reads"]);
        if !reads.is_empty() {
            let reads: Vec<String> = reads.iter().map(|r| r.replace(':', " › ")).collect();
            notes.push(w.f(
                "Reads, never changes, these settings of other mods: {0}.",
                &[&reads.join(", ")],
            ));
        }
        if let Some(pinned) = row["pinned"].as_str() {
            notes.push(w.f("Pinned to {0} in this profile.", &[pinned]));
        }
        if !notes.is_empty() {
            parts.push(Part::new(String::new(), "note", notes));
        }
        if origin.is_none() {
            parts.extend(self.source_link(source_code(row)));
        }
        if let Some(licence) = row["manifest"]["licence"]
            .as_str()
            .or(row["licence"].as_str())
        {
            parts.push(Part::new(w.t("LICENCE"), "chips", vec![licence.to_owned()]));
        }
        parts
    }

    /// Where an installed mod came from, when it is a GameBanana download (Installed's rows only).
    pub(super) fn origin_of(&self, row: &Value) -> Option<&super::origin::Origin> {
        if self.section != Section::Installed {
            return None;
        }
        self.origins.get(field(row, "id"))
    }

    /// This profile's GameBanana origins read again, with the pictures the cache has; and whether GameBanana is on.
    pub(super) fn load_origins(&mut self, root: &Path) {
        if let Ok(settings) = crate::home::settings(root) {
            self.gamebanana_enabled = settings["gameBananaEnabled"] == true;
        }
        let profile = match &self.identity {
            Some((profile, _)) => Some(profile.clone()),
            None => crate::players::current_dir(root).ok(),
        };
        self.origins = profile.map_or_else(Default::default, |p| super::origin::read(root, &p));
        for id in self.origins.values().map(|o| o.gamebanana) {
            if !self.origin_pictures.contains_key(&id)
                && let Some(pixels) = super::origin::picture(root, id)
            {
                self.origin_pictures.insert(id, pixels);
            }
        }
    }

    /// Where the side card says a mod is from: GameBanana, its repository, or a file (a built-in mod says nothing).
    fn source_name(&self, row: &Value) -> String {
        if builtin(row) {
            String::new()
        } else if self.origin_of(row).is_some() {
            "GameBanana".to_owned()
        } else if !field(row, "source").is_empty() {
            self.source_label(field(row, "source"))
        } else {
            self.words.t("Added from a file")
        }
    }

    /// The SOURCE CODE section: a link the player opens in the browser, when the mod gives an https:// address.
    pub(super) fn source_link(&self, url: Option<&str>) -> Option<Part> {
        let url = url.filter(|u| link_ok(u))?;
        Some(Part::new(
            self.words.t("SOURCE CODE"),
            "link",
            vec![url.to_owned(), shown_link(url)],
        ))
    }

    /// Under the list: what will not load, and whether the build must run again.
    pub(super) fn page_notes(&self) -> String {
        let w = &self.words;
        if self.section != Section::Installed {
            return String::new();
        }
        // (only what the player acts on: a mod that will not load says why on its own row)
        let mut notes = Vec::new();
        // (one only waiting for a build is not counted: the rebuild line below says it)
        let off = self.resolution["off"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|o| {
                !self
                    .rows
                    .iter()
                    .any(|r| r["id"] == o["id"] && r["build"]["needs_build"] == true)
            })
            .count();
        if off > 0 {
            notes.push(w.p(
                off,
                "1 mod that is on will not load.",
                "{0} mods that are on will not load.",
                &[],
            ));
        }
        if self.code_changed
            || self
                .rows
                .iter()
                .any(|m| m["on"] == true && m["build"]["needs_build"] == true)
        {
            notes.push(w.t(
                "Code mods changed: rebuild this version (Update on the home page) to apply them.",
            ));
        }
        notes.join("\n")
    }

    pub(super) fn select(&mut self, index: usize) {
        self.selection = index;
        self.review = None;
        self.pending_permissions.clear();
        self.showing_settings = false;
        self.settings.clear();
        let id = field(self.selected(), "id").to_owned();
        self.dependency = self
            .switch_on
            .iter()
            .find(|(m, _)| *m == id)
            .map(|(_, ids)| Dependency::Enable(ids.clone()))
            .or_else(|| self.to_get(&id).map(Dependency::Find));
    }

    /// A required dependency of a mod that will not load that no installed mod gives (missing, or at a version that does
    /// not fit), and no built-in one: got from the sources.
    fn to_get(&self, id: &str) -> Option<String> {
        if self.section != Section::Installed || self.off_of(id).is_none() {
            return None;
        }
        self.needs_of(id)
            .into_iter()
            .find(|n| {
                required(&n["dep"])
                    && matches!(field(n, "state"), "missing" | "wrong-version")
                    && !field(&n["dep"], "id").starts_with("system/")
            })
            .map(|n| field(&n["dep"], "id").to_owned())
    }

    /// The section read again, and the mod that was selected selected again (by its id and path).
    pub(super) fn reload_keeping_selection(&mut self, root: &Path, section: Section) -> Result<()> {
        let selected = self.selected_key();
        self.load(root, section)?;
        self.reselect(selected);
        Ok(())
    }

    /// The selected row's id and path, to find it again after a reload.
    pub(super) fn selected_key(&self) -> Option<(Value, Value)> {
        self.rows
            .get(self.selection)
            .map(|r| (r["id"].clone(), r["path"].clone()))
    }

    pub(super) fn reselect(&mut self, key: Option<(Value, Value)>) {
        if let Some((id, path)) = key
            && let Some(i) = self
                .rows
                .iter()
                .position(|r| r["id"] == id && r["path"] == path)
        {
            self.select(i);
        }
    }

    pub(super) fn category(&mut self, index: usize) {
        let Some(category) = self.categories.get(index) else {
            return;
        };
        self.category = index;
        self.rows = self
            .catalog
            .iter()
            .filter(|r| {
                index == 0
                    || names(&r["categories"])
                        .iter()
                        .chain(names(&r["tags"]).iter())
                        .any(|c| c.eq_ignore_ascii_case(category))
            })
            .cloned()
            .collect();
        self.select(0);
    }

    /// Discover's `search`: only what fits this game, a hundred a page, its words after `--` so one that starts with a
    /// dash is text to the builder, not an option.
    fn search_command(&self, page: usize) -> Vec<OsString> {
        let mut cmd = args(&["search", "--fits", "--per-page", "100", "--page"]);
        cmd.push(page.to_string().into());
        if let CatalogSource::Repository(url) = &self.catalog_source {
            cmd.extend(args(&["--source", url]));
        }
        let words: Vec<&str> = self
            .query
            .split_whitespace()
            .filter(|w| !w.contains('\0'))
            .collect();
        if !words.is_empty() {
            cmd.push("--".into());
            cmd.extend(words.into_iter().map(OsString::from));
        }
        cmd
    }

    /// What the next page of Discover's results asks the builder, and its page, when there are more.
    pub(super) fn more_request(&self) -> Option<(Vec<OsString>, usize)> {
        let next = self.page + 1;
        (self.section == Section::Discover && self.catalog.len() < self.total)
            .then(|| (self.search_command(next), next))
    }

    /// The next page of Discover's results, read here (the page waits for it).
    #[cfg(test)]
    #[allow(dead_code)] // (its tests are unix-only)
    pub(super) fn load_more(&mut self, root: &Path) -> Result<()> {
        let (command, next) = self
            .more_request()
            .context("There are no more mods to show.")?;
        let (data, _) = self.run(root, &command)?;
        self.take_more(next, &data)
    }

    /// A next page read in the background ([`Screen::more_request`]): added, or its failure said. Whether it failed.
    pub(super) fn more_read(&mut self, page: usize, data: Result<Value>) -> bool {
        // (the catalog was read again meanwhile)
        if self.section != Section::Discover || self.page + 1 != page {
            return false;
        }
        match data.and_then(|data| self.take_more(page, &data)) {
            Ok(()) => false,
            Err(error) => {
                self.message = self.say(&error);
                self.failed = true;
                true
            }
        }
    }

    /// Discover's next page, added to the results shown (the category and the selection kept).
    fn take_more(&mut self, next: usize, data: &Value) -> Result<()> {
        let more = data["mods"]
            .as_array()
            .context("The builder returned an unreadable mod list.")?;
        if more.is_empty() {
            // (the builder's count was too high: nothing more to ask for)
            self.total = self.catalog.len();
            return Ok(());
        }
        self.page = next;
        self.total = data["total"].as_u64().map_or(self.total, |t| t as usize);
        self.catalog.extend(more.iter().cloned());
        self.load_catalog_icons();
        let (selection, category) = (self.selection, self.category);
        self.category(category);
        self.select(selection.min(self.rows.len().saturating_sub(1)));
        Ok(())
    }

    pub(super) fn load(&mut self, root: &Path, section: Section) -> Result<()> {
        self.section = section;
        self.rows.clear();
        self.catalog.clear();
        self.catalog_icons.clear();
        self.categories.clear();
        self.category = 0;
        self.switch_on.clear();
        self.select(0);
        self.page = 0;
        self.total = 0;
        if self.permissions.is_empty()
            && let Ok((table, _)) = self.run(root, &args(&["permissions"]))
        {
            self.permissions = super::words::Permissions::parse(&table);
        }
        if section != Section::Sources {
            self.load_origins(root);
        }
        let cmd = match section {
            Section::Installed => args(&["installed"]),
            Section::Discover => self.search_command(0),
            Section::Sources => args(&["source", "list"]),
        };
        let response =
            if section == Section::Discover && self.catalog_source == CatalogSource::GameBanana {
                Ok((serde_json::json!({"mods": []}), String::new()))
            } else {
                self.run(root, &cmd)
            };
        let (data, notes) = match response {
            Ok(reply) => {
                self.basic = false;
                reply
            }
            Err(e) if e.is::<super::builder::MissingTools>() => {
                self.basic = true;
                if section == Section::Sources {
                    self.section = Section::Installed;
                }
                if self.section == Section::Installed {
                    self.rows = super::local::installed_rows(&crate::players::current_dir(root)?)?;
                }
                return Ok(());
            }
            Err(e) => return Err(e),
        };
        let rows = if section == Section::Sources {
            &data
        } else {
            &data["mods"]
        };
        self.rows = rows
            .as_array()
            .context("The builder returned an unreadable mod list.")?
            .clone();
        if matches!(section, Section::Installed | Section::Discover)
            && let Ok((list, _)) = self.run(root, &args(&["source", "list"]))
        {
            self.source_names = list
                .as_array()
                .into_iter()
                .flatten()
                .map(|s| (field(s, "url").to_owned(), field(s, "name").to_owned()))
                .collect();
        }
        // (the builder's notes repeat its rows as text: the page shows the rows)
        let _ = notes;
        match section {
            Section::Installed => {
                self.profile_mods = self.rows.clone();
                // (once the builder says what needs a build, the page says no more than it does)
                if self
                    .rows
                    .iter()
                    .any(|r| r["build"]["needs_build"].is_boolean())
                    && !self.rows.iter().any(|r| r["build"]["needs_build"] == true)
                {
                    self.code_changed = false;
                }
                // (the player's own mods in load order, then the built-in ones as a group of their own)
                self.rows.sort_by_key(builtin);
                self.resolution = match self.run(root, &args(&["resolve"])) {
                    Ok((r, _)) => r,
                    Err(error) => {
                        self.message = self.say(&error);
                        self.failed = true;
                        Value::Null
                    }
                };
                self.preview_needs(root);
            }
            Section::Discover => {
                self.total = data["total"]
                    .as_u64()
                    .map_or(self.rows.len(), |t| t as usize);
                if let Ok((own, _)) = self.run(root, &args(&["installed"])) {
                    self.profile_mods = own["mods"].as_array().cloned().unwrap_or_default();
                }
                self.catalog = self.rows.clone();
                self.load_catalog_icons();
                self.categories.push(self.words.t("All categories"));
                let mut available = std::collections::BTreeSet::new();
                let mut tags_command = args(&["tags"]);
                if let CatalogSource::Repository(url) = &self.catalog_source {
                    tags_command.extend(args(&["--source", url]));
                }
                if self.catalog_source != CatalogSource::GameBanana
                    && let Ok((tags, _)) = self.run(root, &tags_command)
                {
                    for key in ["categories", "tags"] {
                        for t in tags[key].as_array().into_iter().flatten() {
                            available.insert(field(t, "name").to_owned());
                        }
                    }
                } else {
                    for r in &self.rows {
                        available.extend(names(&r["categories"]).into_iter().map(str::to_owned));
                    }
                }
                available.remove("");
                self.categories.extend(available);
            }
            Section::Sources => {
                let bad: Vec<String> = self
                    .rows
                    .iter()
                    .filter_map(|s| {
                        s["error"]
                            .as_str()
                            .map(|e| self.words.f("{0} could not be read: {1}", &[name(s), e]))
                    })
                    .collect();
                if !bad.is_empty() {
                    self.failed = true;
                    self.message = bad.join(" ");
                }
            }
        }
        self.select(0);
        Ok(())
    }

    /// "Switch on what it needs", worked out by the game's resolver: `resolve --on` its required dependencies that are
    /// off, then theirs the preview says are off too (three rounds at most), offered only when the preview has it load.
    fn preview_needs(&mut self, root: &Path) {
        let mut found = Vec::new();
        for row in &self.rows {
            let id = field(row, "id");
            if !on(row) || self.off_of(id).is_none() {
                continue;
            }
            let mut ids: Vec<String> = self
                .needs_of(id)
                .into_iter()
                .filter(|n| required(&n["dep"]) && field(n, "state") == "off")
                .map(|n| field(&n["dep"], "id").to_owned())
                .collect();
            if ids.is_empty() {
                continue;
            }
            for _ in 0..3 {
                let Ok(cmd) = preview_args(&ids) else { break };
                let Ok((r, _)) = self.run(root, &cmd) else {
                    break;
                };
                if names(&r["order"]).contains(&id) {
                    found.push((id.to_owned(), ids));
                    break;
                }
                let more: std::collections::BTreeSet<String> = ids
                    .iter()
                    .map(String::as_str)
                    .chain([id])
                    .flat_map(|m| r["needs"][m].as_array().into_iter().flatten())
                    .filter(|n| required(&n["dep"]) && field(n, "state") == "off")
                    .map(|n| field(&n["dep"], "id").to_owned())
                    .filter(|d| !ids.contains(d))
                    .collect();
                if more.is_empty() {
                    break;
                }
                ids.extend(more);
            }
        }
        self.switch_on = found;
    }

    pub(super) fn paint(&self, ui: &MainWindow) {
        let w = &self.words;
        let m = ui.global::<Mods>();
        self.paint_online(ui);
        m.set_choosing_default_sources(self.choosing_default_sources);
        m.set_basic(self.basic);
        // (the repositories are a sheet over Discover: the page under it keeps what it showed)
        m.set_sheet_open(self.section == Section::Sources);
        if self.section == Section::Sources {
            let rows = self.rows.iter().map(|r| self.row(r)).collect::<Vec<_>>();
            m.set_sheet_rows(ModelRc::from(rows.as_slice()));
            m.set_sheet_card(self.repository_card());
            m.set_sheet_index(if self.rows.is_empty() {
                -1
            } else {
                self.selection as i32
            });
            self.paint_review(ui);
            m.set_status(self.message.as_str().into());
            m.set_status_error(self.failed && !self.message.is_empty());
            return;
        }
        m.set_section(self.section.name().into());
        m.set_has_sources(!self.source_names.is_empty());
        let sources = self.catalog_sources();
        let index = sources
            .iter()
            .position(|(source, _)| source == &self.catalog_source)
            .unwrap_or_default();
        m.set_source_options(ModelRc::from(
            sources
                .into_iter()
                .map(|(_, label)| slint::SharedString::from(label))
                .collect::<Vec<_>>()
                .as_slice(),
        ));
        m.set_source_index(index as i32);
        let searching = self.sort_searching();
        m.set_sort_searching(searching);
        m.set_sort_index(
            super::online::Sort::options(searching)
                .iter()
                .position(|sort| *sort == self.sort.fitted(searching))
                .unwrap_or_default() as i32,
        );
        m.set_can_load_more(self.section == Section::Discover && self.catalog.len() < self.total);
        m.set_categories(ModelRc::from(
            self.categories
                .iter()
                .map(slint::SharedString::from)
                .collect::<Vec<_>>()
                .as_slice(),
        ));
        m.set_category_index(self.category as i32);
        m.set_active_profile(
            self.identity
                .as_ref()
                .map_or_else(slint::SharedString::default, |(profile, _)| {
                    profile.to_string_lossy().as_ref().into()
                }),
        );
        m.set_index(if self.rows.is_empty() {
            -1
        } else {
            self.selection as i32
        });
        let rows = self.rows.iter().map(|r| self.row(r)).collect::<Vec<_>>();
        m.set_rows(ModelRc::from(rows.as_slice()));
        let (own, system): (Vec<ModRow>, Vec<ModRow>) =
            rows.iter().cloned().partition(|r| !r.system);
        m.set_own_rows(ModelRc::from(own.as_slice()));
        m.set_system_rows(ModelRc::from(system.as_slice()));
        let row = self.selected();
        m.set_selected_name(
            if self.section == Section::Installed {
                shown_name(row)
            } else {
                name(row)
            }
            .into(),
        );
        let origin = self.origin_of(row);
        m.set_selected_byline(
            byline(
                w,
                Some(field(&row["manifest"], "author"))
                    .filter(|a| !a.is_empty())
                    .or(origin.map(|o| o.author.as_str()))
                    .unwrap_or(""),
                origin
                    .map(|o| o.version.as_str())
                    .filter(|v| !v.is_empty())
                    .or(row["version"].as_str())
                    .or(row["latest"]["version"].as_str())
                    .unwrap_or(""),
                &if self.section == Section::Installed && !row.is_null() {
                    self.source_name(row)
                } else {
                    String::new()
                },
            )
            .into(),
        );
        m.set_selected_system(row["system"] == true);
        m.set_selected_tags(ModelRc::from(
            match self.section {
                Section::Installed => self.chips(row),
                Section::Discover => names(&row["categories"])
                    .into_iter()
                    .chain(names(&row["tags"]))
                    .map(str::to_owned)
                    .collect(),
                _ => Vec::new(),
            }
            .into_iter()
            .map(slint::SharedString::from)
            .collect::<Vec<_>>()
            .as_slice(),
        ));
        m.set_selected_safety(
            if self.section == Section::Installed {
                self.safety(row)
            } else {
                String::new()
            }
            .into(),
        );
        let mine = self.installed_row(row);
        m.set_selected_installed(mine.is_some());
        m.set_selected_on(mine.is_some_and(on));
        m.set_selected_switchable(mine.is_some_and(|r| {
            if builtin(r) {
                !always_on(r) && field(r, "state") != "broken"
            } else {
                field(r, "state") != "missing"
            }
        }));
        let own = self.rows.iter().filter(|r| !builtin(r)).count();
        m.set_own_count(own as i32);
        m.set_own_split(
            self.rows
                .iter()
                .take(own)
                .position(loads_last)
                .unwrap_or(own) as i32,
        );
        m.set_own_place(if builtin(row) {
            0
        } else {
            self.selection as i32 + 1
        });
        m.set_can_earlier(self.can_move(self.selection.checked_sub(1)));
        m.set_can_later(self.can_move(self.selection.checked_add(1)));
        m.set_selected_pinned(row["pinned"].is_string());
        // (only what it needs: a mod that needs nothing else says nothing)
        let needs: Vec<&str> = row["manifest"]["dependencies"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|d| required(d))
            .map(|d| field(d, "id"))
            .collect();
        m.set_selected_needs(needs.join(", ").into());
        m.set_needs_import(row["loose"] == true);
        m.set_update_version(shown_version(&self.update_of(row)).into());
        // (a mod that is on but whose code waits for its warning again: its side card's button says Allow)
        m.set_asks_again(
            mine.is_some_and(|r| on(r) && r["trust"]["asks"] == true && r["warning"].is_string()),
        );
        let settings = mine
            .and_then(|r| r["manifest"]["settings"].as_array())
            .map_or(0, Vec::len);
        m.set_settings_label(
            if settings == 0 {
                String::new()
            } else {
                w.p(settings, "1 setting", "{0} settings", &[])
            }
            .into(),
        );
        m.set_dependency_action(
            match &self.dependency {
                Some(Dependency::Enable(ids)) => {
                    w.f("Switch on what it needs ({0})", &[&ids.join(", ")])
                }
                Some(Dependency::Find(_)) => w.t("Get what it needs…"),
                None => String::new(),
            }
            .into(),
        );
        m.set_showing_settings(self.showing_settings);
        m.set_settings(ModelRc::from(self.setting_rows().as_slice()));
        let text = if row.is_null() {
            match self.section {
                Section::Installed if self.basic => w.t("Add an extracted folder containing romfs or exefs. Before building with an ExeFS patch, the launcher asks for your approval."),
                Section::Installed => w.t("Discover mods from the repositories you follow, or add a .zip, .rar, .7z, .lsmod or mod folder from your computer."),
                Section::Sources => {
                    w.t("Add the address of a mod repository to inspect its contents and signing key.")
                }
                _ => w.t("Choose a mod to see its details."),
            }
        } else if self.section == Section::Installed {
            String::new()
        } else {
            self.description(row, self.section)
        };
        m.set_selected_detail(text.into());
        m.set_selected_parts(parts_model(&if row.is_null() {
            Vec::new()
        } else if self.section == Section::Discover {
            self.discover_parts(row)
        } else if self.section == Section::Installed {
            self.installed_parts(row)
        } else {
            Vec::new()
        }));
        self.paint_online_selection(ui);
        m.set_notes(self.page_notes().into());
        self.paint_review(ui);
        m.set_status(self.message.as_str().into());
        m.set_status_error(self.failed && !self.message.is_empty());
    }

    pub(super) fn catalog_sources(&self) -> Vec<(CatalogSource, String)> {
        let mut sources = vec![(CatalogSource::All, self.words.t("All repositories"))];
        sources.extend(self.source_names.iter().map(|(url, _)| {
            (
                CatalogSource::Repository(url.clone()),
                self.source_label(url),
            )
        }));
        if self.gamebanana_enabled {
            sources.push((CatalogSource::GameBanana, "GameBanana".to_owned()));
        }
        sources
    }

    fn paint_review(&self, ui: &MainWindow) {
        let w = &self.words;
        let m = ui.global::<Mods>();
        let review = self.review.as_ref();
        let permissions = !self.pending_permissions.is_empty();
        m.set_review_open(permissions || review.is_some());
        let review = review.filter(|_| !permissions);
        m.set_review_title(if permissions {
            w.t("Allow mod permissions?").into()
        } else {
            review.map_or("", |r| r.title.as_str()).into()
        });
        let parts: Vec<Part> = match review {
            Some(super::Review {
                source: Some(found),
                ..
            }) => {
                let mut parts = vec![Part::new(
                    format!(
                        "{}   ·   {}",
                        w.t("MODS IT LISTS"),
                        w.p(found.mods.len(), "1 mod", "{0} mods", &[])
                    ),
                    "chips",
                    found.mods.iter().map(|m| super::words::clean(m)).collect(),
                )];
                if !found.key.is_empty() {
                    parts.push(Part::new(
                        w.t("REPOSITORY KEY"),
                        "mono",
                        vec![super::words::clean(&found.key)],
                    ));
                    parts.push(Part::new(String::new(), "note", vec![w.t("Check this key with the repository's author: the builder accepts every later update only when it is signed with it.")]));
                } else {
                    parts.push(Part::new(
                        String::new(),
                        "note",
                        vec![w.t("This repository is unsigned. Its publisher cannot be verified.")],
                    ));
                }
                parts
            }
            Some(r) => r.parts.clone(),
            // (each mod: what it is, one plain sentence, the permissions as chips, its content's hash small at the end)
            None => {
                let mut parts = vec![Part::new(
                    String::new(),
                    "text",
                    vec![w.p(
                        self.pending_permissions.len(),
                        "This mod brings its own code, with full access to the running game. Allow it only if you trust where it came from: you are asked again whenever its code changes.",
                        "These mods bring their own code, with full access to the running game. Allow them only if you trust where they came from: you are asked again whenever their code changes.",
                        &[],
                    )],
                )];
                for grant in &self.pending_permissions {
                    let (id, permissions, hash) = grant.facts();
                    let label = format!("{}   ·   {}", super::words::clean(grant.name()), id);
                    parts.push(Part::new(
                        label,
                        "chips",
                        permissions
                            .iter()
                            .map(|p| w.permission(p, &self.permissions))
                            .collect(),
                    ));
                    let short: String = hash.chars().take(16).collect();
                    parts.push(Part::new(
                        String::new(),
                        "note",
                        vec![format!("SHA-256 {short}…")],
                    ));
                }
                parts
            }
        };
        m.set_review_parts(parts_model(&parts));
        m.set_review_subtitle(
            review
                .map(|r| {
                    r.source
                        .as_ref()
                        .map_or_else(|| r.subtitle.clone(), |f| super::words::clean(&f.host))
                })
                .unwrap_or_default()
                .into(),
        );
        m.set_review_initials(initials(review.map_or("", |r| r.subject.as_str())).into());
        let label = |pick: fn(&super::Review) -> &str, default: &str| -> slint::SharedString {
            review
                .map(pick)
                .filter(|k| !k.is_empty())
                .map_or_else(|| w.t(default), str::to_owned)
                .into()
        };
        m.set_review_keep(label(|r| r.keep.as_str(), "Cancel"));
        m.set_review_go(if permissions {
            w.t("Allow").into()
        } else {
            label(|r| r.go.as_str(), "Confirm")
        });
    }

    /// A repository as the page names it: Longshot's own always "Longshot Mods", another by the name `source list`
    /// gave it, else by its host.
    pub(super) fn source_label(&self, url: &str) -> String {
        if url == super::actions::LONGSHOT_MODS {
            return LONGSHOT_MODS_NAME.to_owned();
        }
        self.source_names
            .iter()
            .find(|(u, name)| u == url && !name.is_empty())
            .map_or_else(
                || host(url).to_owned(),
                |(_, name)| super::words::clean(name),
            )
    }

    /// A row's small line above its name: its version and where it comes from.
    fn meta(&self, r: &Value) -> String {
        let w = &self.words;
        let source_name = |url: &str| self.source_label(url);
        let version = |v: &str| {
            if v.is_empty() {
                String::new()
            } else {
                format!("v{v}")
            }
        };
        let origin = self.origin_of(r);
        let parts: Vec<String> = match self.section {
            // (a GameBanana download as GameBanana's rows say it: from where, by whom, its version there)
            Section::Installed if origin.is_some() => origin.map_or_else(Vec::new, |o| {
                vec![
                    "GameBanana".to_owned(),
                    o.author.clone(),
                    shown_version(&o.version),
                ]
            }),
            // (its version and the repository it came from; a mod added from a file needs no more)
            Section::Installed => vec![
                version(field(r, "version")),
                if builtin(r) || field(r, "source").is_empty() {
                    String::new()
                } else {
                    source_name(field(r, "source"))
                },
            ],
            // (where it comes from, who made it, then its version: as GameBanana's rows)
            Section::Discover => vec![
                source_name(field(r, "source")),
                [
                    &r["author"],
                    &r["latest"]["author"],
                    &r["latest"]["manifest"]["author"],
                ]
                .into_iter()
                .find_map(|a| a.as_str().filter(|a| !a.is_empty()))
                .or_else(|| field(r, "id").split_once('/').map(|(owner, _)| owner))
                .unwrap_or("")
                .to_owned(),
                version(field(&r["latest"], "version")),
            ],
            Section::Sources => vec![
                field(r, "url")
                    .strip_prefix("https://")
                    .map_or("", host)
                    .to_owned(),
                r["mods"]
                    .as_u64()
                    .map_or_else(String::new, |n| w.p(n as usize, "1 mod", "{0} mods", &[])),
            ],
        };
        parts
            .into_iter()
            .filter(|p| !p.is_empty())
            .collect::<Vec<_>>()
            .join(" · ")
    }

    /// The selected repository as its card: the builder's own fields (name, URL, count), and the key it showed.
    fn repository_card(&self) -> RepoCard {
        let Some(r) = self.rows.get(self.selection) else {
            return RepoCard::default();
        };
        let url = field(r, "url");
        let key = Some(field(r, "key"))
            .filter(|k| !k.is_empty())
            .or_else(|| self.source_keys.get(url).map(String::as_str))
            .unwrap_or("");
        let mut place = url.strip_prefix("https://").unwrap_or(url).split('/');
        let host = place.next().unwrap_or("");
        let owner = place.next().filter(|o| !o.contains('.')).unwrap_or("");
        let chars: Vec<char> = key.chars().collect();
        let short = if chars.len() > 24 {
            let head: String = chars[..14].iter().collect();
            let tail: String = chars[chars.len() - 6..].iter().collect();
            format!("{head}…{tail}")
        } else {
            key.to_owned()
        };
        RepoCard {
            name: repository_name(r).into(),
            host: if owner.is_empty() {
                host.into()
            } else {
                format!("{host}/{owner}").into()
            },
            url: url.into(),
            mods: r["mods"]
                .as_u64()
                .map_or_else(String::new, |n| {
                    self.words.p(n as usize, "1 mod", "{0} mods", &[])
                })
                .into(),
            key: key.into(),
            key_short: short.into(),
            added: !url.is_empty() && url == self.added_source,
        }
    }

    pub(super) fn row(&self, r: &Value) -> ModRow {
        let w = &self.words;
        let installed = self.section == Section::Installed;
        let title = if installed {
            shown_name(r)
        } else if self.section == Section::Sources {
            repository_name(r)
        } else {
            name(r)
        };
        let initials = initials(title);
        let detail = if installed {
            self.describe(r)
        } else {
            ["summary", "emulator"]
                .iter()
                .find_map(|k| r[k].as_str().filter(|s| !s.is_empty()))
                .unwrap_or("")
                .to_owned()
        };
        let badge = match self.section {
            Section::Installed if r["loose"] == true => w.t("Needs import"),
            Section::Installed if always_on(r) => w.t("Always on"),
            Section::Installed if on(r) => w.t("On"),
            Section::Installed => w.t("Off"),
            Section::Discover if r["installed"].is_string() => w.t("Installed"),
            _ => String::new(),
        };
        let id = field(r, "id");
        let problem = if installed {
            self.status(r).into_iter().next().unwrap_or_default()
        } else {
            String::new()
        };
        let origin = self.origin_of(r);
        ModRow {
            preview: origin
                .and_then(|o| self.origin_pictures.get(&o.gamebanana))
                .or_else(|| self.catalog_icons.get(field(r, "icon")))
                .cloned()
                .map_or_else(slint::Image::default, slint::Image::from_rgba8),
            // (its page on the web: GameBanana's for a download from there, else where its source is)
            browser_url: if let Some(origin) = origin.filter(|o| link_ok(&o.url)) {
                origin.url.as_str().into()
            } else if self.section != Section::Sources {
                source_code(r)
                    .filter(|url| link_ok(url))
                    .unwrap_or_default()
                    .into()
            } else {
                slint::SharedString::default()
            },
            installed: self.section == Section::Discover && r["installed"].is_string(),
            name: title.into(),
            detail: detail.into(),
            badge: badge.into(),
            initials: initials.into(),
            active: on(r),
            tone: id
                .bytes()
                .fold(0u32, |acc, byte| {
                    acc.wrapping_mul(31).wrapping_add(u32::from(byte))
                })
                .rem_euclid(5) as i32,
            update: if installed {
                shown_version(&self.update_of(r))
            } else {
                field(&r["update"], "version").to_owned()
            }
            .into(),
            kind: if installed {
                self.chips(r).join(" · ")
            } else {
                String::new()
            }
            .into(),
            problem: problem.into(),
            system: r["system"] == true,
            last: installed && loads_last(r),
            meta: self.meta(r).into(),
            safety: if installed {
                self.safety(r)
            } else {
                String::new()
            }
            .into(),
            switchable: if r["system"] == true {
                !always_on(r) && field(r, "state") != "broken"
            } else {
                field(r, "state") != "missing"
            },
        }
    }

    /// The version an installed mod can update to: its repository's, else GameBanana's (empty: none).
    fn update_of(&self, row: &Value) -> String {
        let update = field(&row["update"], "version");
        if !update.is_empty() {
            return update.to_owned();
        }
        self.origin_of(row)
            .and_then(|o| self.gamebanana_update(o))
            .unwrap_or_default()
    }

    fn load_catalog_icons(&mut self) {
        for path in self.catalog.iter().filter_map(|row| row["icon"].as_str()) {
            if !self.catalog_icons.contains_key(path)
                && let Some(pixels) = super::online::cached_icon(Path::new(path))
            {
                self.catalog_icons.insert(path.to_owned(), pixels);
            }
        }
    }
}

/// A version as the page writes it: `v1.2` (one that does not start with a digit, as it is).
pub(super) fn shown_version(version: &str) -> String {
    if version.starts_with(|c: char| c.is_ascii_digit()) {
        format!("v{version}")
    } else {
        version.to_owned()
    }
}

/// The side card's line under a mod's name: who made it, its version, where it is from.
pub(super) fn byline(w: &super::words::Words, author: &str, version: &str, source: &str) -> String {
    let by = (!author.is_empty()).then(|| format!("{} {author}", w.t("by")));
    by.into_iter()
        .chain([shown_version(version), source.to_owned()])
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("  ·  ")
}

fn upper_first(text: &str) -> String {
    let mut chars = text.chars();
    chars
        .next()
        .map_or_else(String::new, |c| c.to_uppercase().chain(chars).collect())
}

/// Sections as the page's model: chips packed into lines.
pub(super) fn parts_model(parts: &[Part]) -> ModelRc<crate::ReviewPart> {
    let strings = |items: &[String]| {
        ModelRc::from(
            items
                .iter()
                .map(slint::SharedString::from)
                .collect::<Vec<_>>()
                .as_slice(),
        )
    };
    ModelRc::from(
        parts
            .iter()
            .map(|p| {
                let (label, chips) = if p.style == "tags" {
                    (p.label.clone(), pack(&p.lines))
                } else if p.style == "chips" {
                    let (prefix, lines) = chip_lines(&p.lines);
                    let label = if prefix.is_empty() {
                        p.label.clone()
                    } else {
                        format!("{}   ·   {prefix}/…", p.label)
                    };
                    (label, lines)
                } else {
                    (p.label.clone(), Vec::new())
                };
                crate::ReviewPart {
                    label: label.into(),
                    style: p.style.into(),
                    lines: strings(&p.lines),
                    chip_lines: ModelRc::from(
                        chips
                            .iter()
                            .map(|l| crate::ChipLine { items: strings(l) })
                            .collect::<Vec<_>>()
                            .as_slice(),
                    ),
                }
            })
            .collect::<Vec<_>>()
            .as_slice(),
    )
}

/// Mod ids as chip lines, in reading order: the owner every id shares said once (`longshotmods`), each line filled to
/// about the dialog's width.
pub(super) fn chip_lines(ids: &[String]) -> (String, Vec<Vec<String>>) {
    let owner = |id: &str| id.split_once('/').map(|(o, _)| o.to_owned());
    let prefix = match ids.first().and_then(|id| owner(id)) {
        Some(o)
            if ids
                .iter()
                .all(|id| owner(id).as_deref() == Some(o.as_str())) =>
        {
            o
        }
        _ => String::new(),
    };
    let shown: Vec<String> = ids
        .iter()
        .map(|id| {
            if prefix.is_empty() {
                id.clone()
            } else {
                id[prefix.len() + 1..].to_owned()
            }
        })
        .collect();
    let lines = pack(&shown);
    (prefix, lines)
}

/// Chips in lines, in reading order, each line filled to about the dialog's width.
fn pack(items: &[String]) -> Vec<Vec<String>> {
    let mut lines: Vec<Vec<String>> = Vec::new();
    let mut used = 0usize;
    const LINE: usize = 70;
    for item in items {
        let cost = item.chars().count() + 4;
        if lines.is_empty() || used + cost > LINE {
            lines.push(Vec::new());
            used = 0;
        }
        used += cost;
        lines.last_mut().unwrap().push(item.clone());
    }
    lines
}

/// `resolve --on ID...`: as if those mods were switched on (a preview: nothing is written).
pub(super) fn preview_args(ids: &[String]) -> Result<Vec<std::ffi::OsString>> {
    let mut cmd = args(&["resolve"]);
    for id in ids {
        cmd.extend(args(&["--on", word(id)?]));
    }
    Ok(cmd)
}

/// What a mod does, from the first of `docs` that says it: its `description` (a sentence or two), else its `summary`.
pub(super) fn about(docs: &[&Value]) -> Option<String> {
    ["description", "summary"]
        .iter()
        .flat_map(|key| docs.iter().map(move |d| field(d, key)))
        .find(|t| !t.trim().is_empty())
        .map(str::to_owned)
}

/// Where a mod's source can be read: the repository's `source_code`, else its manifest's `sourceCode`.
pub(super) fn source_code(row: &Value) -> Option<&str> {
    [
        row["source_code"].as_str(),
        row["manifest"]["sourceCode"].as_str(),
    ]
    .into_iter()
    .flatten()
    .find(|u| !u.is_empty())
}

/// Where a link goes, as the side card shows it: the address without `https://`; a long one as its host, `…` and its
/// last two parts (`git.example.org/…/mods/heart-log`), so the host and the mod's own folder both show.
pub(super) fn shown_link(url: &str) -> String {
    let bare = url
        .strip_prefix("https://")
        .unwrap_or(url)
        .trim_end_matches('/');
    let parts: Vec<&str> = bare.split('/').collect();
    if bare.chars().count() <= 48 || parts.len() <= 3 {
        return bare.to_owned();
    }
    format!("{}/…/{}", parts[0], parts[parts.len() - 2..].join("/"))
}

/// Whether `url` may be opened in the browser: `https://`, a host, no space or control character.
pub(crate) fn link_ok(url: &str) -> bool {
    url.len() <= 1024
        && url.strip_prefix("https://").is_some_and(|rest| {
            !rest.is_empty()
                && !rest.starts_with('/')
                && !url.chars().any(|c| c.is_whitespace() || c.is_control())
        })
}

/// Longshot's own repository as the page names it, whatever its file says.
pub(super) const LONGSHOT_MODS_NAME: &str = "Longshot Mods";

/// A repository's name as the launcher shows it: Longshot's own always as "Longshot Mods", whatever its file says.
fn repository_name(r: &Value) -> &str {
    if field(r, "url") == super::actions::LONGSHOT_MODS {
        LONGSHOT_MODS_NAME
    } else {
        name(r)
    }
}

/// An address's host: `https://git.example/a/b` is `git.example` (a bare host is itself).
pub(super) fn host(url: &str) -> &str {
    let rest = url.strip_prefix("https://").unwrap_or(url);
    rest.split('/').next().unwrap_or(rest)
}

#[cfg(test)]
mod catalog_tests {
    use super::*;

    #[test]
    fn new_repositories_show_icons_and_browser_links_when_provided() -> Result<()> {
        use image::{ExtendedColorType, ImageEncoder as _, codecs::png::PngEncoder};
        let home = tempfile::tempdir()?;
        let media = home.path().join("mods/media");
        std::fs::create_dir_all(&media)?;
        let icon = media.join("example.png");
        PngEncoder::new(std::fs::File::create(&icon)?).write_image(
            &[255, 0, 0, 255],
            1,
            1,
            ExtendedColorType::Rgba8,
        )?;
        let row = serde_json::json!({"id":"a/example", "name":"Example", "icon":icon, "source_code":"https://example.org/mods/example"});
        let mut screen = Screen {
            section: Section::Discover,
            catalog: vec![row.clone()],
            ..Default::default()
        };
        screen.load_catalog_icons();
        let shown = screen.row(&row);
        assert_eq!(shown.preview.size().width, 1);
        assert_eq!(shown.browser_url, "https://example.org/mods/example");
        let fallback =
            screen.row(&serde_json::json!({"name":"Example", "source_code":"file:///example"}));
        assert_eq!(fallback.preview.size().width, 0);
        assert_eq!(fallback.initials, "E");
        assert!(fallback.browser_url.is_empty());
        Ok(())
    }
}
