//! Home and session-log presentation for the native shell.
use crate::{MainWindow, NewsPost, Players, Shell};
use serde::Deserialize;
use slint::{ComponentHandle, Model, ModelRc, VecModel};
use std::io::Read;

/// The website's News: every post's title, day, summary and page, newest first.
const NEWS: &str = "https://raw.githubusercontent.com/Yeetbot159/Yeetshot/main/news.json";
const NEWS_PAGE: &str = "https://raw.githubusercontent.com/Yeetbot159/Yeetshot/news/";
/// The most posts the panel lists, and the most bytes read of the list.
const NEWS_SHOWN: usize = 20;
const NEWS_MAX_BYTES: u64 = 1 << 20;

#[derive(Deserialize)]
struct NewsList {
    posts: Vec<Post>,
}

#[derive(Deserialize)]
struct Post {
    title: String,
    date: String,
    #[serde(default)]
    description: String,
    url: String,
}

/// The posts a list names, in its order: only those whose page is on the website, so a click opens nothing else.
fn news_posts(json: &[u8]) -> anyhow::Result<Vec<NewsPost>> {
    let list: NewsList = serde_json::from_slice(json)?;
    Ok(list
        .posts
        .into_iter()
        .filter(|p| {
            p.url
                .starts_with("https://raw.githubusercontent.com/Yeetbot159/Yeetshot/")
                && !p.title.trim().is_empty()
        })
        .take(NEWS_SHOWN)
        .map(|p| NewsPost {
            title: p.title.into(),
            date: p.date.into(),
            summary: p.description.into(),
            url: p.url.into(),
        })
        .collect())
}

fn fetch_news() -> anyhow::Result<Vec<NewsPost>> {
    let mut json = Vec::new();
    crate::update::open(NEWS)?
        .into_reader()
        .take(NEWS_MAX_BYTES + 1)
        .read_to_end(&mut json)?;
    anyhow::ensure!(
        json.len() as u64 <= NEWS_MAX_BYTES,
        "The news list is too large."
    );
    news_posts(&json)
}

/// Fetches the posts once, in the background; until then, or when they cannot be fetched, the panel keeps its welcome.
fn load_news(ui: &MainWindow) {
    let weak = ui.as_weak();
    std::thread::spawn(move || {
        let posts = match fetch_news() {
            Ok(posts) => posts,
            Err(e) => {
                eprintln!("News: {e:#}");
                return;
            }
        };
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = weak.upgrade() {
                ui.global::<Shell>()
                    .set_news(ModelRc::new(VecModel::from(posts)));
            }
        });
    });
}

pub fn refresh(ui: &MainWindow) {
    let players = ui.global::<Players>();
    if let Some(row) = players
        .get_profiles()
        .iter()
        .find(|row| row.id == players.get_profile_id())
    {
        let shell = ui.global::<Shell>();
        shell.set_last_played(if row.last_played.is_empty() {
            "—".into()
        } else {
            row.last_played
        });
        shell.set_profile_mods(row.installed_mod_count);
    }
}

pub fn bind(ui: &MainWindow) {
    ui.global::<crate::MenuValues>().on_index(|model, value| {
        model
            .iter()
            .position(|entry| entry == value)
            .map_or(-1, |i| i as i32)
    });
    let weak = ui.as_weak();
    ui.global::<Shell>().on_open_posts(move || {
        if let Err(e) = open::that_detached(NEWS_PAGE)
            && let Some(ui) = weak.upgrade()
        {
            ui.set_notice(e.to_string().into());
        }
    });
    let weak = ui.as_weak();
    ui.global::<Shell>().on_open_post(move |url| {
        if !url.starts_with("https://raw.githubusercontent.com/Yeetbot159/Yeetshot/") {
            return;
        }
        if let Err(e) = open::that_detached(url.as_str())
            && let Some(ui) = weak.upgrade()
        {
            ui.set_notice(e.to_string().into());
        }
    });
    let weak = ui.as_weak();
    ui.global::<Shell>().on_navigate(move |page| {
        if let Some(ui) = weak.upgrade() {
            ui.invoke_navigate(page);
        }
    });
    refresh(ui);
    load_news(ui);
}

#[cfg(test)]
mod tests {
    use super::news_posts;

    #[test]
    fn news_keeps_the_websites_posts_in_order() {
        let json = br#"{"posts": [
            {"title": "Longshot 4.0", "date": "2026-12-05", "description": "Out today.",
             "url": "https://raw.githubusercontent.com/Yeetbot159/Yeetshot/news/longshot-4-0-0/"},
            {"title": "Elsewhere", "date": "2026-12-01", "url": "https://example.com/"},
            {"title": "Older", "date": "2026-11-01", "url": "https://raw.githubusercontent.com/Yeetbot159/Yeetshot/news/older/"}
        ]}"#;
        let posts = news_posts(json).unwrap();
        let titles: Vec<&str> = posts.iter().map(|p| p.title.as_str()).collect();
        assert_eq!(titles, ["Longshot 4.0", "Older"]);
        assert_eq!(posts[0].summary, "Out today.");
        assert_eq!(posts[1].summary, "");
    }

    #[test]
    fn news_that_is_not_a_list_is_an_error() {
        assert!(news_posts(b"<html>").is_err());
    }
}
