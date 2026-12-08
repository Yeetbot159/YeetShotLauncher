use super::{
    Details, Download, Entry, Listing, OnlineInstall, agent, install_choice, is_https, preview,
    words,
};
use anyhow::{Context, Result, ensure};
use html5gum::{Token, Tokenizer};
use serde::Deserialize;
use std::{collections::HashMap, time::Duration};
use url::Url;

const HOST: &str = "gamebanana.com";
const GAME_ID: u64 = 26242;
const PAGE_SIZE: usize = 15;
const ITEM_API: &str = "https://api.gamebanana.com/Core/Item/Data";

pub(super) fn page_url(id: u64) -> String {
    format!("https://{HOST}/mods/{id}")
}

/// The orders GameBanana can list the game's mods in, as the sort picker shows them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Sort {
    /// The game's feed as GameBanana orders it; for a search, the best matches first.
    #[default]
    Default,
    MostDownloaded,
    MostLiked,
    /// A search's one popularity order: it has none by downloads or likes.
    Popular,
    Newest,
    Updated,
}

impl Sort {
    /// The sort picker's options, in its order (ui/mods.slint has their words): a search's, or the browse list's.
    pub(crate) fn options(searching: bool) -> &'static [Sort] {
        if searching {
            &[Sort::Default, Sort::Popular, Sort::Newest, Sort::Updated]
        } else {
            &[
                Sort::Default,
                Sort::MostDownloaded,
                Sort::MostLiked,
                Sort::Newest,
                Sort::Updated,
            ]
        }
    }

    /// This order as one of the options when `searching` or not: downloads and likes become popularity in a search,
    /// and popularity becomes downloads when the search is cleared.
    pub(crate) fn fitted(self, searching: bool) -> Sort {
        match (self, searching) {
            (Sort::MostDownloaded | Sort::MostLiked, true) => Sort::Popular,
            (Sort::Popular, false) => Sort::MostDownloaded,
            (sort, _) => sort,
        }
    }

    /// The `Mod/Index` order the browse list asks for (none: the game's own feed).
    fn browse_sort(self) -> Option<&'static str> {
        match self.fitted(false) {
            Sort::Default => None,
            Sort::MostDownloaded | Sort::Popular => Some("Generic_MostDownloaded"),
            Sort::MostLiked => Some("Generic_MostLiked"),
            Sort::Newest => Some("Generic_Newest"),
            Sort::Updated => Some("Generic_LatestUpdated"),
        }
    }

    /// The search's order.
    fn search_order(self) -> &'static str {
        match self.fitted(true) {
            Sort::Default => "best_match",
            Sort::MostDownloaded | Sort::MostLiked | Sort::Popular => "popularity",
            Sort::Newest => "date",
            Sort::Updated => "udate",
        }
    }
}

/// What GameBanana is asked for: words to search for (none: every mod of the game), in an order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Query {
    pub(crate) text: String,
    pub(crate) sort: Sort,
}

impl From<&str> for Query {
    fn from(text: &str) -> Self {
        Self {
            text: text.to_owned(),
            sort: Sort::Default,
        }
    }
}

fn browse_url(query: &Query, page: u32) -> Url {
    let path = match (query.text.is_empty(), query.sort.browse_sort()) {
        (false, _) => "Util/Search/Results".to_owned(),
        (true, None) => format!("Game/{GAME_ID}/Subfeed"),
        (true, Some(_)) => "Mod/Index".to_owned(),
    };
    let mut url = api_url(&path);
    {
        let mut pairs = url.query_pairs_mut();
        pairs
            .append_pair("_sModelName", "Mod")
            .append_pair("_nPerpage", &PAGE_SIZE.to_string())
            .append_pair("_nPage", &page.to_string());
        if !query.text.is_empty() {
            pairs
                .append_pair("_idGameRow", &GAME_ID.to_string())
                .append_pair("_sSearchString", &query.text)
                .append_pair("_sOrder", query.sort.search_order());
        } else if let Some(sort) = query.sort.browse_sort() {
            pairs
                .append_pair("_aFilters[Generic_Game]", &GAME_ID.to_string())
                .append_pair("_sSort", sort);
        }
    }
    url
}

pub(super) fn browse(query: &Query, page: u32) -> Result<Listing> {
    let url = browse_url(query, page);
    let searching = !query.text.is_empty();
    let Some(listing) = json::<Feed>(&url, Duration::from_secs(20))? else {
        return Ok(Listing::default());
    };
    let mods = listing
        .mods
        .into_iter()
        .filter(|entry| {
            entry.kind == "Mod"
                && (searching || !mature(entry.rated, entry.visibility.as_deref()))
                && entry
                    .game
                    .as_ref()
                    .map_or(!searching, |game| game.id == GAME_ID)
        })
        .take(PAGE_SIZE)
        .collect::<Vec<_>>();
    let mut files = file_choices(&mods);
    Ok(Listing {
        has_next: !listing.meta.complete,
        mods: mods
            .into_iter()
            .map(|entry| Entry {
                id: entry.id,
                name: words::clean(&entry.name),
                author: entry
                    .author
                    .map_or_else(String::new, |author| words::clean(&author.name)),
                version: words::clean(entry.version.as_deref().unwrap_or_default()),
                install: files.remove(&entry.id).unwrap_or(OnlineInstall::Unknown),
                preview: entry.preview.and_then(|media| media.first()),
            })
            .collect(),
    })
}

/// The feed omits file counts. Fetch them together so browsing does not load every mod's profile.
fn file_choices(mods: &[Submission]) -> HashMap<u64, OnlineInstall> {
    if mods.is_empty() {
        return HashMap::new();
    }
    let mut url = Url::parse(ITEM_API).expect("fixed GameBanana item URL");
    {
        let mut query = url.query_pairs_mut();
        query
            .append_pair("return_keys", "1")
            .append_pair("format", "json_min");
        for entry in mods {
            query
                .append_pair("itemtype[]", "Mod")
                .append_pair("itemid[]", &entry.id.to_string())
                .append_pair("fields[]", "Url().sProfileUrl(),Files().aFiles()");
        }
    }
    // The profile still has the exact file list if the batch request fails.
    json::<Vec<serde_json::Value>>(&url, Duration::from_secs(4))
        .ok()
        .flatten()
        .into_iter()
        .flatten()
        .filter_map(|row| serde_json::from_value::<FileListing>(row).ok()?.choice())
        .collect()
}

#[derive(Deserialize)]
struct FileListing {
    #[serde(rename = "Url().sProfileUrl()")]
    page: Option<String>,
    #[serde(rename = "Files().aFiles()")]
    files: Option<FileList>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum FileList {
    ById(HashMap<String, ReleaseFile>),
    Array(Vec<ReleaseFile>),
}

impl FileListing {
    fn choice(self) -> Option<(u64, OnlineInstall)> {
        let id = self
            .page?
            .strip_prefix("https://gamebanana.com/mods/")?
            .parse()
            .ok()?;
        let files = match self.files? {
            FileList::ById(files) => files.into_values().collect(),
            FileList::Array(files) => files,
        };
        Some((
            id,
            install_choice(
                files
                    .iter()
                    .filter(|file| !file.archived)
                    .map(|file| (file.name.as_str(), file.size)),
            ),
        ))
    }
}

fn plain_description(html: &str) -> String {
    let mut text = String::new();
    let mut hidden = None;
    for token in Tokenizer::new(html).flatten() {
        match token {
            Token::StartTag(tag) if hidden.is_none() => match tag.name.as_ref() {
                b"script" | b"style" | b"template" | b"iframe" | b"svg" if !tag.self_closing => {
                    hidden = Some(tag.name)
                }
                name if paragraph_boundary(name) => text.push('\n'),
                _ => {}
            },
            Token::EndTag(tag) => {
                if hidden.as_ref() == Some(&tag.name) {
                    hidden = None;
                } else if hidden.is_none() && paragraph_boundary(tag.name.as_ref()) {
                    text.push('\n');
                }
            }
            Token::String(run) if hidden.is_none() => {
                text.extend(String::from_utf8_lossy(&run).chars().map(|character| {
                    if character.is_whitespace() {
                        ' '
                    } else {
                        character
                    }
                }));
            }
            _ => {}
        }
    }
    words::clean_text(&text)
        .lines()
        .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn paragraph_boundary(name: &[u8]) -> bool {
    matches!(
        name,
        b"p" | b"br"
            | b"div"
            | b"li"
            | b"hr"
            | b"blockquote"
            | b"td"
            | b"th"
            | b"h1"
            | b"h2"
            | b"h3"
            | b"h4"
            | b"h5"
            | b"h6"
    )
}

pub(super) fn details(id: u64) -> Result<Details> {
    let details = json::<Profile>(
        &api_url(&format!("Mod/{id}/ProfilePage")),
        Duration::from_secs(20),
    )?
    .context("GameBanana no longer lists this mod.")?;
    ensure!(
        details.id == id && details.game.id == GAME_ID,
        "This listing is for a different game."
    );
    Ok(Details {
        name: words::clean(&details.name),
        author: details
            .author
            .map_or_else(String::new, |author| words::clean(&author.name)),
        version: words::clean(details.version.as_deref().unwrap_or_default()),
        category: details
            .category
            .map_or_else(String::new, |category| words::clean(&category.name)),
        description: plain_description(details.description.as_deref().unwrap_or_default()),
        licence: plain_description(details.licence.as_deref().unwrap_or_default()),
        files: details
            .files
            .into_iter()
            .filter(|file| !file.archived)
            .map(|file| Download {
                url: Url::parse(&format!("https://{HOST}/dl/{}", file.id))
                    .expect("fixed GameBanana download URL"),
                id: file.id,
                name: file.name,
                size: file.size,
                description: file.description,
                version: file.version,
            })
            .collect(),
    })
}

/// GameBanana flags mature mods with content ratings and a visibility other than `show`.
fn mature(rated: bool, visibility: Option<&str>) -> bool {
    rated || visibility.is_some_and(|v| v != "show")
}

fn api_url(path: &str) -> Url {
    Url::parse(&format!("https://{HOST}/apiv11/{path}")).expect("fixed GameBanana API URL")
}

pub(super) fn allowed(url: &Url, files: bool) -> bool {
    is_https(url)
        && match url.host_str() {
            Some(HOST) => true,
            Some("files.gamebanana.com") => files,
            Some(host) if files => host
                .strip_prefix("filecache")
                .and_then(|host| host.strip_suffix(".gamebanana.com"))
                .is_some_and(|number| {
                    !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit())
                }),
            _ => false,
        }
}

fn json<T: serde::de::DeserializeOwned>(url: &Url, timeout: Duration) -> Result<Option<T>> {
    ensure!(
        allowed(url, false)
            || (is_https(url)
                && url.host_str() == Some("api.gamebanana.com")
                && url.path() == "/Core/Item/Data"),
        "This URL is outside the GameBanana catalog."
    );
    let mut reply = agent(timeout)
        .get(url.as_str())
        .header("Accept", "application/json")
        .call()
        .context("Could not reach GameBanana")?;
    ensure!(
        reply.status() == 200,
        "GameBanana could not load the catalog (HTTP {}).",
        reply.status().as_u16()
    );
    let bytes = reply
        .body_mut()
        .with_config()
        .limit(4 << 20)
        .read_to_vec()?;
    parse_response(&bytes)
}

fn parse_response<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> Result<Option<T>> {
    // The search endpoint sends an empty 200 response when there are no matches.
    if bytes.is_empty() {
        return Ok(None);
    }
    serde_json::from_slice(bytes)
        .map(Some)
        .context("GameBanana returned an unreadable catalog response")
}

#[derive(Deserialize)]
struct Game {
    #[serde(rename = "_idRow")]
    id: u64,
}

#[derive(Deserialize)]
struct Feed {
    #[serde(rename = "_aRecords")]
    mods: Vec<Submission>,
    #[serde(rename = "_aMetadata")]
    meta: Metadata,
}

#[derive(Deserialize)]
struct Metadata {
    #[serde(rename = "_bIsComplete")]
    complete: bool,
}

#[derive(Deserialize)]
struct Submission {
    #[serde(rename = "_idRow")]
    id: u64,
    #[serde(rename = "_sName")]
    name: String,
    #[serde(rename = "_sModelName")]
    kind: String,
    #[serde(rename = "_aGame")]
    game: Option<Game>,
    /// GameBanana flags mature content here. Such mods stay out of the browse list but can be searched for.
    #[serde(rename = "_bHasContentRatings", default)]
    rated: bool,
    #[serde(rename = "_sInitialVisibility")]
    visibility: Option<String>,
    #[serde(rename = "_aSubmitter")]
    author: Option<Named>,
    #[serde(rename = "_sVersion")]
    version: Option<String>,
    #[serde(rename = "_aPreviewMedia")]
    preview: Option<preview::Media>,
}

#[derive(Deserialize)]
struct Named {
    #[serde(rename = "_sName")]
    name: String,
}

#[derive(Deserialize)]
struct Profile {
    #[serde(rename = "_idRow")]
    id: u64,
    #[serde(rename = "_sName")]
    name: String,
    #[serde(rename = "_aGame")]
    game: Game,
    #[serde(default, rename = "_aFiles")]
    files: Vec<ReleaseFile>,
    #[serde(rename = "_aSubmitter")]
    author: Option<Named>,
    #[serde(rename = "_sVersion")]
    version: Option<String>,
    #[serde(rename = "_aCategory")]
    category: Option<Named>,
    #[serde(rename = "_sText")]
    description: Option<String>,
    #[serde(rename = "_sLicense")]
    licence: Option<String>,
}

#[derive(Deserialize)]
struct ReleaseFile {
    #[serde(rename = "_idRow")]
    id: u64,
    #[serde(rename = "_sFile")]
    name: String,
    #[serde(rename = "_nFilesize")]
    size: u64,
    #[serde(rename = "_sDescription")]
    description: Option<String>,
    #[serde(rename = "_sVersion")]
    version: Option<String>,
    #[serde(default, rename = "_bIsArchived")]
    archived: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mature_mods_are_recognised() {
        assert!(mature(true, Some("hide")));
        assert!(mature(true, None));
        assert!(mature(false, Some("warn")));
        assert!(!mature(false, Some("show")));
        assert!(!mature(false, None));
    }

    #[test]
    fn each_sort_asks_for_its_own_order() {
        let url = |text: &str, sort| {
            browse_url(
                &Query {
                    text: text.into(),
                    sort,
                },
                2,
            )
            .to_string()
        };
        let feed = url("", Sort::Default);
        assert!(feed.contains("/apiv11/Game/26242/Subfeed?"), "{feed}");
        assert!(!feed.contains("_sSort"), "{feed}");
        // every option the browse list offers, each its own order
        let browsing = [
            (Sort::MostDownloaded, "Generic_MostDownloaded"),
            (Sort::MostLiked, "Generic_MostLiked"),
            (Sort::Newest, "Generic_Newest"),
            (Sort::Updated, "Generic_LatestUpdated"),
        ];
        assert_eq!(Sort::options(false)[1..], browsing.map(|(sort, _)| sort));
        for (sort, order) in browsing {
            let index = url("", sort);
            assert!(index.contains("/apiv11/Mod/Index?"), "{index}");
            assert!(
                index.contains("_aFilters%5BGeneric_Game%5D=26242"),
                "{index}"
            );
            assert!(
                index.contains(&format!("_sSort={order}&"))
                    || index.ends_with(&format!("_sSort={order}")),
                "{index}"
            );
            assert!(index.contains("_nPage=2"), "{index}");
            assert!(allowed(
                &browse_url(
                    &Query {
                        text: String::new(),
                        sort
                    },
                    1
                ),
                false
            ));
        }
        // and every option a search offers
        let searching = [
            (Sort::Default, "best_match"),
            (Sort::Popular, "popularity"),
            (Sort::Newest, "date"),
            (Sort::Updated, "udate"),
        ];
        assert_eq!(Sort::options(true), searching.map(|(sort, _)| sort));
        for (sort, order) in searching {
            let search = url("link", sort);
            assert!(search.contains("/apiv11/Util/Search/Results?"), "{search}");
            assert!(search.contains(&format!("_sOrder={order}")), "{search}");
            assert!(!search.contains("_sSort"), "{search}");
        }
    }

    #[test]
    fn an_order_moves_to_an_option_of_the_search_or_browse_list() {
        for searching in [false, true] {
            for sort in [
                Sort::Default,
                Sort::MostDownloaded,
                Sort::MostLiked,
                Sort::Popular,
                Sort::Newest,
                Sort::Updated,
            ] {
                assert!(Sort::options(searching).contains(&sort.fitted(searching)));
            }
        }
        assert_eq!(Sort::MostLiked.fitted(true), Sort::Popular);
        assert_eq!(Sort::Popular.fitted(false), Sort::MostDownloaded);
        assert_eq!(Sort::Newest.fitted(true), Sort::Newest);
    }

    #[test]
    fn a_search_with_no_results_is_an_empty_page() -> Result<()> {
        assert!(parse_response::<Feed>(b"")?.is_none());
        assert!(parse_response::<Feed>(b"<html>").is_err());
        Ok(())
    }

    #[test]
    fn a_discovery_action_counts_only_current_files() -> Result<()> {
        let mut item: serde_json::Value = serde_json::from_str(
            r#"{"Url().sProfileUrl()": "https://gamebanana.com/mods/123", "Files().aFiles()": {
                "4": {"_idRow": 4, "_sFile": "current.zip", "_nFilesize": 100},
                "5": {"_idRow": 5, "_sFile": "old.zip", "_nFilesize": 100, "_bIsArchived": true}
            }}"#,
        )?;
        let choice = |value| serde_json::from_value::<FileListing>(value).ok()?.choice();
        assert_eq!(choice(item.clone()), Some((123, OnlineInstall::Single)));
        item["Files().aFiles()"]["5"]["_bIsArchived"] = false.into();
        assert_eq!(choice(item.clone()), Some((123, OnlineInstall::Multiple)));
        item["Files().aFiles()"] = serde_json::json!([]);
        assert_eq!(choice(item.clone()), Some((123, OnlineInstall::None)));
        item["Files().aFiles()"] =
            serde_json::json!([{"_idRow": 4, "_sFile": "current.rar", "_nFilesize": 100}]);
        assert_eq!(choice(item.clone()), Some((123, OnlineInstall::Single)));
        item["Files().aFiles()"][0]["_sFile"] = "current.7z".into();
        assert_eq!(choice(item.clone()), Some((123, OnlineInstall::Single)));
        item["Files().aFiles()"][0]["_sFile"] = "current.tar".into();
        assert_eq!(
            choice(item.clone()),
            Some((123, OnlineInstall::Unsupported))
        );
        item["Url().sProfileUrl()"] = "https://example.com/mods/123".into();
        assert_eq!(choice(item), None);
        Ok(())
    }

    #[test]
    fn profile_descriptions_keep_paragraphs_and_render_as_plain_text() {
        assert_eq!(
            plain_description(
                "<h2>Changes</h2>\n<p>New <b>models</b> &amp; textures.<br>Choose a version.</p><script>hidden</script>"
            ),
            "Changes\n\nNew models & textures.\n\nChoose a version."
        );
    }
}
