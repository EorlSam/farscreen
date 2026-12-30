//! Content of the tray menu as plain data; tray.rs turns it into a native menu.

use serde_json::{Value, json};

use crate::state::{TrayReceiver, TrayState};

#[derive(Debug, Clone, PartialEq)]
pub enum MenuItem {
    Separator,
    Action {
        label: String,
        action: Action,
    },
    Toggle {
        label: String,
        checked: bool,
        action: Action,
    },
    Disabled {
        label: String,
    },
    Submenu {
        label: String,
        enabled: bool,
        items: Vec<MenuItem>,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    OpenPanel,
    /// A `Command` of src/shared/commands.ts.
    Command(Value),
}

const MAX_RECEIVERS: usize = 12;

/// Windows treats '&' in menu labels as an accelerator marker, Linux '_'.
const MARKER: &str = if cfg!(windows) { "&" } else { "_" };

fn label(text: &str) -> String {
    text.replace(MARKER, &MARKER.repeat(2))
}

fn can_receive(r: &TrayReceiver) -> bool {
    r.online && r.auth != "unsupported"
}

pub fn tray_menu(state: &TrayState) -> Vec<MenuItem> {
    let action = |label: String, action| MenuItem::Action { label, action };
    let command = |label: String, command| MenuItem::Action {
        label,
        action: Action::Command(command),
    };
    let toggle = |label: String, checked: bool, command| MenuItem::Toggle {
        label,
        checked,
        action: Action::Command(command),
    };

    let mut items = vec![
        action("Open Farscreen".into(), Action::OpenPanel),
        MenuItem::Separator,
    ];
    for session in &state.sessions {
        let name = state.receiver_name(&session.receiver_id);
        if session.source.kind != "media" {
            if session.state == "active" {
                items.push(command(
                    label(&format!("Pause sending to {name}")),
                    json!({ "type": "session.pause", "receiverId": session.receiver_id }),
                ));
            } else if session.state == "paused" {
                items.push(command(
                    label(&format!("Resume sending to {name}")),
                    json!({ "type": "session.resume", "receiverId": session.receiver_id }),
                ));
            }
        }
        items.push(command(
            label(&format!("Stop sending to {name}")),
            json!({ "type": "receiver.disconnect", "receiverId": session.receiver_id }),
        ));
    }
    if state.sessions.len() > 1 {
        items.push(command(
            "Stop sending to all".into(),
            json!({ "type": "sessions.stopAll" }),
        ));
    }

    let displays: Vec<_> = state
        .sources
        .iter()
        .filter(|s| {
            s.kind == "display" || (s.kind.is_empty() && s.source_id.starts_with("screen:"))
        })
        .collect();
    let default_display = displays.first().copied();
    let can_send = state.selected_source.is_some() || default_display.is_some();

    let mut targets: Vec<_> = state
        .receivers
        .iter()
        .filter(|r| can_receive(r) && !state.sessions.iter().any(|s| s.receiver_id == r.id))
        .collect();
    targets.sort_by_cached_key(|r| r.name.to_lowercase());
    if targets.is_empty() {
        if state.sessions.is_empty() {
            items.push(MenuItem::Disabled {
                label: "No devices found yet".into(),
            });
        }
    } else {
        items.push(MenuItem::Submenu {
            label: "Send to".into(),
            enabled: can_send,
            items: targets
                .iter()
                .take(MAX_RECEIVERS)
                .map(|r| {
                    let cmd = if state.selected_source.is_none()
                        && let Some(display) = default_display
                    {
                        json!({
                            "type": "receiver.connect",
                            "receiverId": r.id,
                            "source": { "kind": "display", "sourceId": display.source_id }
                        })
                    } else {
                        json!({ "type": "receiver.connect", "receiverId": r.id })
                    };
                    command(label(&r.name), cmd)
                })
                .collect(),
        });
    }

    items.push(MenuItem::Separator);

    let mut source_items = Vec::new();
    for (idx, display) in displays.iter().enumerate() {
        let checked = match &state.selected_source {
            Some(sel) => sel.kind == "display" && sel.source_id == display.source_id,
            None => idx == 0,
        };
        source_items.push(toggle(
            label(&display.name),
            checked,
            json!({
                "type": "source.select",
                "source": { "kind": "display", "sourceId": display.source_id }
            }),
        ));
    }
    if !source_items.is_empty() {
        source_items.push(MenuItem::Separator);
    }
    let audio_selected = state
        .selected_source
        .as_ref()
        .is_some_and(|s| s.kind == "audio");
    source_items.push(toggle(
        "Computer sound".into(),
        audio_selected,
        json!({ "type": "source.select", "source": { "kind": "audio" } }),
    ));
    if state.virtual_display.controllable {
        source_items.push(MenuItem::Separator);
        let cmd = if state.virtual_display.active {
            json!({ "type": "virtualDisplay.disable" })
        } else {
            json!({ "type": "virtualDisplay.enable" })
        };
        source_items.push(toggle(
            "Extra screen".into(),
            state.virtual_display.active,
            cmd,
        ));
    }
    items.push(MenuItem::Submenu {
        label: "Source".into(),
        enabled: true,
        items: source_items,
    });
    items.push(command(
        "Choose files…".into(),
        json!({ "type": "media.browse" }),
    ));
    items.push(toggle(
        "Include sound".into(),
        state.settings.send_audio,
        json!({
            "type": "settings.update",
            "patch": { "sendAudio": !state.settings.send_audio }
        }),
    ));
    if cfg!(windows)
        && state.settings.send_audio
        && state
            .selected_source
            .as_ref()
            .is_some_and(|s| s.kind == "window")
    {
        items.push(toggle(
            "Only window sound".into(),
            state.settings.window_audio_only,
            json!({
                "type": "settings.update",
                "patch": { "windowAudioOnly": !state.settings.window_audio_only }
            }),
        ));
    }
    items.push(MenuItem::Separator);
    #[cfg(target_os = "linux")]
    let restart = state.update.as_ref().is_some_and(|u| u.restart);
    #[cfg(windows)]
    let restart = false;
    if restart {
        items.push(command(
            "Restart to use the new version".into(),
            json!({ "type": "app.installUpdate" }),
        ));
    } else if let Some(update) = state.update.as_ref().filter(|u| u.status == "ready") {
        items.push(update_item(update.version.as_deref()));
    }
    items.push(command(
        "Settings".into(),
        json!({ "type": "app.openSettings" }),
    ));
    items.push(command(
        "Quit Farscreen".into(),
        json!({ "type": "app.quit" }),
    ));
    items
}

#[cfg(windows)]
fn update_item(version: Option<&str>) -> MenuItem {
    let version = version.unwrap_or("the new version");
    MenuItem::Action {
        label: label(&format!("Restart to update to {version}")),
        action: Action::Command(json!({ "type": "app.installUpdate" })),
    }
}

/// The package manager installs it, so this opens the page of the release, as the pages do.
#[cfg(target_os = "linux")]
fn update_item(version: Option<&str>) -> MenuItem {
    const RELEASES: &str = concat!(env!("CARGO_PKG_REPOSITORY"), "/releases");
    // It comes from the network and becomes part of an address.
    let plain = |v: &&str| {
        v.chars()
            .all(|c| c.is_ascii_alphanumeric() || ".-".contains(c))
    };
    let (text, url) = match version.filter(plain) {
        Some(v) => (format!("Get Farscreen {v}"), format!("{RELEASES}/tag/v{v}")),
        None => ("Get the new version".into(), RELEASES.into()),
    };
    MenuItem::Action {
        label: label(&text),
        action: Action::Command(json!({ "type": "app.openExternal", "url": url })),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{TraySource, TrayUpdate, tests::sample};

    fn commands(items: &[MenuItem]) -> Vec<&str> {
        items
            .iter()
            .filter_map(|i| match i {
                MenuItem::Action {
                    action: Action::Command(c),
                    ..
                }
                | MenuItem::Toggle {
                    action: Action::Command(c),
                    ..
                } => c["type"].as_str(),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn offers_what_is_possible_right_now() {
        let idle = tray_menu(&sample(&[]));
        let labels = idle.iter().find_map(|i| match i {
            MenuItem::Submenu {
                label,
                items,
                enabled: true,
            } if label == "Send to" => Some(items),
            _ => None,
        });
        let labels: Vec<_> = labels
            .into_iter()
            .flatten()
            .map(|i| match i {
                MenuItem::Action { label, .. } => label.as_str(),
                _ => "",
            })
            .collect();
        let speaker = if cfg!(windows) {
            "R&&B speaker"
        } else {
            "R&B speaker"
        };
        assert_eq!(labels, ["Living room", speaker]);

        let mut active_and_paused = sample(&["a", "b"]);
        active_and_paused.sessions[1].state = "paused".into();
        let menu = tray_menu(&active_and_paused);
        assert_eq!(
            commands(&menu),
            [
                "session.pause",
                "receiver.disconnect",
                "session.resume",
                "receiver.disconnect",
                "sessions.stopAll",
                "media.browse",
                "settings.update",
                "app.openSettings",
                "app.quit"
            ]
        );
        // "No devices found yet" only appears when there are neither targets nor sessions.
        let says_none = |state| {
            let none = |i: &MenuItem| matches!(i, MenuItem::Disabled { label } if label.starts_with("No devices"));
            tray_menu(&state).iter().any(none)
        };
        assert!(!says_none(sample(&["a", "b"])));
        let mut nothing = sample(&[]);
        nothing.receivers.clear();
        assert!(says_none(nothing));

        let mut busy = sample(&["a", "b"]);
        busy.update = Some(TrayUpdate {
            status: "ready".into(),
            ..TrayUpdate::default()
        });
        assert_eq!(
            commands(&tray_menu(&busy)),
            [
                "session.pause",
                "receiver.disconnect",
                "session.pause",
                "receiver.disconnect",
                "sessions.stopAll",
                "media.browse",
                "settings.update",
                if cfg!(windows) {
                    "app.installUpdate"
                } else {
                    "app.openExternal"
                },
                "app.openSettings",
                "app.quit"
            ]
        );

        // Fallback display allows sending even when selected_source is None.
        let mut no_sel = sample(&[]);
        no_sel.selected_source = None;
        let send_menu = tray_menu(&no_sel).into_iter().find_map(|i| match i {
            MenuItem::Submenu {
                label,
                enabled,
                items,
            } if label == "Send to" => Some((enabled, items)),
            _ => None,
        });
        let (enabled, send_items) = send_menu.unwrap();
        assert!(enabled);
        let first_cmd = match &send_items[0] {
            MenuItem::Action {
                action: Action::Command(c),
                ..
            } => c.clone(),
            _ => panic!("expected command"),
        };
        assert_eq!(
            first_cmd,
            json!({
                "type": "receiver.connect",
                "receiverId": "a",
                "source": { "kind": "display", "sourceId": "screen:0:0" }
            })
        );

        // Source submenu checks active display or computer sound, and Include sound toggles sendAudio.
        let mut audio_mode = sample(&[]);
        audio_mode.selected_source = Some(TraySource {
            kind: "audio".into(),
            source_id: String::new(),
        });
        audio_mode.settings.send_audio = false;
        let audio_menu = tray_menu(&audio_mode);
        let source_items = audio_menu.iter().find_map(|i| match i {
            MenuItem::Submenu { label, items, .. } if label == "Source" => Some(items),
            _ => None,
        });
        let source_items = source_items.unwrap();
        assert!(matches!(
            &source_items[0],
            MenuItem::Toggle { label, checked: false, action: Action::Command(c) }
            if label == "Display 1" && c["type"] == "source.select" && c["source"]["sourceId"] == "screen:0:0"
        ));
        assert!(matches!(
            &source_items[2],
            MenuItem::Toggle { label, checked: true, action: Action::Command(c) }
            if label == "Computer sound" && c["type"] == "source.select" && c["source"]["kind"] == "audio"
        ));
        assert!(audio_menu.iter().any(|i| matches!(
            i,
            MenuItem::Toggle { label, checked: false, action: Action::Command(c) }
            if label == "Include sound" && c == &json!({ "type": "settings.update", "patch": { "sendAudio": true } })
        )));

        // Extra screen toggle appears when controllable, and Only window sound when sharing a window on Windows.
        let mut win_vdd = sample(&[]);
        win_vdd.selected_source = Some(TraySource {
            kind: "window".into(),
            source_id: "window:42".into(),
        });
        win_vdd.virtual_display.controllable = true;
        win_vdd.virtual_display.active = true;
        let win_menu = tray_menu(&win_vdd);
        let win_sources = win_menu
            .iter()
            .find_map(|i| match i {
                MenuItem::Submenu { label, items, .. } if label == "Source" => Some(items),
                _ => None,
            })
            .unwrap();
        assert!(win_sources.iter().any(|i| matches!(
            i,
            MenuItem::Toggle { label, checked: true, action: Action::Command(c) }
            if label == "Extra screen" && c == &json!({ "type": "virtualDisplay.disable" })
        )));
        let has_window_audio = win_menu.iter().any(|i| matches!(
            i,
            MenuItem::Toggle { label, checked: true, action: Action::Command(c) }
            if label == "Only window sound" && c == &json!({ "type": "settings.update", "patch": { "windowAudioOnly": false } })
        ));
        assert_eq!(has_window_audio, cfg!(windows));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_installed_update_restarts() {
        let mut state = sample(&[]);
        state.update = Some(TrayUpdate {
            status: "ready".into(),
            version: Some("1.2.3".into()),
            restart: true,
        });
        let menu = tray_menu(&state);
        let commands = commands(&menu);
        assert!(commands.contains(&"app.installUpdate"));
        assert!(commands.iter().all(|c| *c != "app.openExternal"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_update_opens_the_page_of_its_release() {
        let url = |version| match update_item(version) {
            MenuItem::Action {
                action: Action::Command(c),
                ..
            } => c["url"].as_str().unwrap_or_default().to_owned(),
            _ => String::new(),
        };
        let releases = "https://github.com/tomtomat0/farscreen/releases";
        assert_eq!(
            url(Some("1.2.3-beta.1")),
            format!("{releases}/tag/v1.2.3-beta.1")
        );
        assert_eq!(url(Some("1/../../evil")), releases);
        assert_eq!(url(None), releases);
        assert_eq!(label("my_tv & more"), "my__tv & more");
    }
}
