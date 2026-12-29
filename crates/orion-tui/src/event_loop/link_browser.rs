//! `b` on a CLAUDE ACCOUNTS row: the browser that account's links open in,
//! picked from this Mac's and their profiles, or typed. The list opens on
//! what the disk knows; Safari's profiles land in it once Safari has named
//! them ([`crate::safari_profile::profiles`]).

use orion_core::harness::LinkBrowser;

use super::{back_on_the_account, save_config};
use crate::app::{App, ContextMenu, MenuAction, MenuFilter, MenuItem, Overlay};
use crate::config::Config;
use crate::safari_profile::Listed;
use crate::view_jobs::Answer;

/// Rows on screen at once: a menu doesn't scroll, so the profiles past
/// these are reached by typing.
const SHOWN: usize = 18;

/// Open the list for account `id`, and ask Safari for its profiles.
pub(super) fn open(app: &mut App, id: &str) {
    let cfg = Config::load();
    let items = rows(&cfg, id, &Listed::Names(Vec::new()));
    let mut menu = ContextMenu {
        title: Some(format!(
            "Open links in · {}",
            cfg.effective_harness_by_id(id).display_label()
        )),
        items: Vec::new(),
        at: None,
        hover: 0,
        area: ratatui::layout::Rect::default(),
        parent: None,
        filter: Some(MenuFilter {
            query: String::new(),
            all: items,
            limit: Some(SHOWN),
        }),
        message: None,
    };
    menu.set_filter("");
    app.overlay = Some(Overlay::Menu(menu));
    if let Some(jobs) = &app.view_jobs {
        let id = id.to_string();
        jobs.run_detached(move || {
            let listed = crate::safari_profile::profiles();
            Some(Answer::SafariProfiles { id, listed })
        });
    }
}

/// Safari has answered: its profiles go into account `id`'s list, if it is
/// still up, with the filter and the cursor where they were.
pub(super) fn land(app: &mut App, id: &str, listed: Listed) {
    let Some(Overlay::Menu(menu)) = &mut app.overlay else {
        return;
    };
    if menu.link_browser_of() != Some(id) {
        return;
    }
    let on = menu.items.get(menu.hover).map(|item| item.action.clone());
    let query = menu.filter_query().to_string();
    if let Some(filter) = &mut menu.filter {
        filter.all = rows(&Config::load(), id, &listed);
    }
    menu.set_filter(&query);
    if let Some(at) = menu
        .items
        .iter()
        .position(|i| Some(&i.action) == on.as_ref())
    {
        menu.hover = at;
    }
    app.dirty = true;
}

/// The default browser, this Mac's with their profiles, the one picked if
/// it is none of those, then the row to type one on.
fn rows(cfg: &Config, id: &str, safari: &Listed) -> Vec<MenuItem> {
    let current = cfg.link_browser(id);
    let names: &[String] = match safari {
        Listed::Names(names) => names,
        Listed::Closed => &[],
    };
    let mut picks: Vec<Option<LinkBrowser>> = std::iter::once(None)
        .chain(crate::open_url::picks(names).into_iter().map(Some))
        .collect();
    if !picks.iter().any(|pick| pick.as_ref() == current) {
        picks.insert(1, current.cloned());
    }
    let mut items: Vec<MenuItem> = picks
        .into_iter()
        .map(|browser| {
            let mut label = match &browser {
                None => "Default browser".to_string(),
                some => crate::open_url::name(some.as_ref()),
            };
            if browser.as_ref() == current {
                label.push_str(" ✓");
            }
            let bare_safari = browser
                .as_ref()
                .is_some_and(|b| b.app == "Safari" && b.profile.is_none());
            let item = MenuItem::new(
                label,
                MenuAction::SetLinkBrowser {
                    id: id.to_string(),
                    browser,
                },
            );
            if bare_safari && *safari == Listed::Closed {
                item.with_note("open it to list its profiles")
            } else {
                item
            }
        })
        .collect();
    items.push(MenuItem::new(
        "Type a browser and profile…",
        MenuAction::TypeLinkBrowser(id.to_string()),
    ));
    items
}

/// Save `browser` as account `id`'s, picked or typed, and land back on its
/// row. A Safari profile may need its window opened, so macOS is asked for
/// ACCESSIBILITY there and then when orion hasn't got it.
pub(super) fn choose(app: &mut App, id: &str, browser: Option<LinkBrowser>) {
    let mut cfg = Config::load();
    cfg.set_link_browser(id, browser);
    if !save_config(app, &cfg) {
        return super::open_claude_accounts(app, Some(id));
    }
    let browser = cfg.link_browser(id);
    let note = if crate::open_url::needs_accessibility(browser) {
        crate::accessibility::ask();
        format!(
            "So Orion can open that profile's window, {}",
            crate::accessibility::WHERE
        )
    } else {
        match browser {
            None => "its links open in the default browser".to_string(),
            some => format!("its links open in {}", crate::open_url::label(some)),
        }
    };
    back_on_the_account(app, id, Ok(note));
}
