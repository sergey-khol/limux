use std::cell::Cell;
use std::rc::Rc;

use adw::prelude::*;
use gtk::gio;
use gtk::glib;
use gtk::glib::variant::ToVariant;
use gtk4 as gtk;
use libadwaita as adw;

use crate::app_config;
use crate::window::{show_runtime_error, State};

const PORTAL_DESKTOP_SERVICE: &str = "org.freedesktop.portal.Desktop";
const PORTAL_DESKTOP_PATH: &str = "/org/freedesktop/portal/desktop";
const PORTAL_SETTINGS_INTERFACE: &str = "org.freedesktop.portal.Settings";
const PORTAL_APPEARANCE_NAMESPACE: &str = "org.freedesktop.appearance";
const PORTAL_COLOR_SCHEME_KEY: &str = "color-scheme";
const GNOME_INTERFACE_SCHEMA: &str = "org.gnome.desktop.interface";
const GNOME_COLOR_SCHEME_KEY: &str = "color-scheme";
const PORTAL_THEME_READ_TIMEOUT_MS: i32 = 500;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum PortalColorSchemePreference {
    #[default]
    Unknown,
    Default,
    Dark,
    Light,
}

impl PortalColorSchemePreference {
    pub(crate) fn from_raw(raw: u32) -> Option<Self> {
        match raw {
            0 => Some(Self::Default),
            1 => Some(Self::Dark),
            2 => Some(Self::Light),
            _ => None,
        }
    }

    fn resolved(self, gnome_prefers_dark: Option<bool>) -> Option<bool> {
        match self {
            Self::Dark => Some(true),
            Self::Light => Some(false),
            Self::Default | Self::Unknown => gnome_prefers_dark,
        }
    }
}

pub(crate) fn adw_color_scheme_for(scheme: app_config::ColorScheme) -> adw::ColorScheme {
    match scheme {
        app_config::ColorScheme::System => adw::ColorScheme::Default,
        app_config::ColorScheme::Dark => adw::ColorScheme::ForceDark,
        app_config::ColorScheme::Light => adw::ColorScheme::ForceLight,
    }
}

pub(crate) fn gnome_interface_settings() -> Option<gio::Settings> {
    let schema = gio::SettingsSchemaSource::default()?.lookup(GNOME_INTERFACE_SCHEMA, true)?;
    if !schema.has_key(GNOME_COLOR_SCHEME_KEY) {
        return None;
    }

    Some(gio::Settings::new_full(
        &schema,
        None::<&gio::SettingsBackend>,
        None::<&str>,
    ))
}

fn gnome_prefers_dark_from_raw(raw: &str) -> Option<bool> {
    match raw {
        "prefer-dark" => Some(true),
        "default" | "prefer-light" => Some(false),
        _ => None,
    }
}

fn gnome_prefers_dark(settings: &gio::Settings) -> Option<bool> {
    gnome_prefers_dark_from_raw(settings.string(GNOME_COLOR_SCHEME_KEY).as_str())
}

#[cfg(test)]
pub(crate) fn gtk_system_prefers_dark_from_raw(raw: Option<i32>) -> Option<bool> {
    match raw {
        Some(value) if value == gtk::ffi::GTK_INTERFACE_COLOR_SCHEME_DARK => Some(true),
        Some(value)
            if value == gtk::ffi::GTK_INTERFACE_COLOR_SCHEME_LIGHT
                || value == gtk::ffi::GTK_INTERFACE_COLOR_SCHEME_DEFAULT =>
        {
            Some(false)
        }
        Some(value) if value == gtk::ffi::GTK_INTERFACE_COLOR_SCHEME_UNSUPPORTED => None,
        Some(_) => Some(false),
        None => None,
    }
}

pub(crate) fn resolve_system_prefers_dark(
    portal_color_scheme_preference: PortalColorSchemePreference,
    gnome_interface_settings: Option<&gio::Settings>,
) -> Option<bool> {
    resolved_system_prefers_dark(
        portal_color_scheme_preference,
        gnome_interface_settings.and_then(gnome_prefers_dark),
    )
}

pub(crate) fn resolved_system_prefers_dark(
    portal_color_scheme_preference: PortalColorSchemePreference,
    gnome_prefers_dark: Option<bool>,
) -> Option<bool> {
    portal_color_scheme_preference.resolved(gnome_prefers_dark)
}

fn portal_color_scheme_preference_from_response(
    response: &glib::Variant,
) -> Option<PortalColorSchemePreference> {
    let value = response.try_child_get::<glib::Variant>(0).ok().flatten()?;
    PortalColorSchemePreference::from_raw(value.try_get::<u32>().ok()?)
}

fn portal_setting_changed_preference(
    parameters: &glib::Variant,
) -> Option<PortalColorSchemePreference> {
    let (namespace, key, value) = parameters
        .try_get::<(String, String, glib::Variant)>()
        .ok()?;
    if namespace != PORTAL_APPEARANCE_NAMESPACE || key != PORTAL_COLOR_SCHEME_KEY {
        return None;
    }

    PortalColorSchemePreference::from_raw(value.try_get::<u32>().ok()?)
}

fn sync_system_prefers_dark_change(
    state: &State,
    style_manager: &adw::StyleManager,
    system_prefers_dark: &Cell<Option<bool>>,
    updated_preference: Option<bool>,
) {
    if updated_preference == system_prefers_dark.get() {
        return;
    }

    system_prefers_dark.set(updated_preference);
    sync_ghostty_color_scheme_for_config(
        style_manager,
        updated_preference,
        &state.borrow().config.borrow().appearance,
    );
}

fn sync_portal_color_scheme_preference_change(
    state: &State,
    style_manager: &adw::StyleManager,
    system_prefers_dark: &Cell<Option<bool>>,
    portal_color_scheme_preference: &Cell<PortalColorSchemePreference>,
    gnome_interface_settings: Option<&gio::Settings>,
    updated_preference: PortalColorSchemePreference,
) {
    if updated_preference == portal_color_scheme_preference.get() {
        return;
    }

    portal_color_scheme_preference.set(updated_preference);
    let resolved_preference =
        resolve_system_prefers_dark(updated_preference, gnome_interface_settings);
    sync_system_prefers_dark_change(
        state,
        style_manager,
        system_prefers_dark,
        resolved_preference,
    );
}

pub(crate) fn connect_portal_appearance_watch_async(
    gnome_interface_settings: Option<gio::Settings>,
    state: State,
    style_manager: adw::StyleManager,
    system_prefers_dark: Rc<Cell<Option<bool>>>,
    portal_color_scheme_preference: Rc<Cell<PortalColorSchemePreference>>,
) {
    gio::DBusProxy::for_bus(
        gio::BusType::Session,
        gio::DBusProxyFlags::NONE,
        None::<&gio::DBusInterfaceInfo>,
        PORTAL_DESKTOP_SERVICE,
        PORTAL_DESKTOP_PATH,
        PORTAL_SETTINGS_INTERFACE,
        None::<&gio::Cancellable>,
        move |result| {
            let Ok(proxy) = result else {
                return;
            };

            read_portal_appearance_preference_async(
                &proxy,
                gnome_interface_settings.clone(),
                state.clone(),
                style_manager.clone(),
                system_prefers_dark.clone(),
                portal_color_scheme_preference.clone(),
            );

            let subscription = connect_portal_appearance_watch(
                &proxy,
                gnome_interface_settings.clone(),
                state.clone(),
                style_manager.clone(),
                system_prefers_dark.clone(),
                portal_color_scheme_preference.clone(),
            );
            state.borrow_mut()._theme_portal_signal = subscription;
        },
    );
}

fn read_portal_appearance_preference_async(
    proxy: &gio::DBusProxy,
    gnome_interface_settings: Option<gio::Settings>,
    state: State,
    style_manager: adw::StyleManager,
    system_prefers_dark: Rc<Cell<Option<bool>>>,
    portal_color_scheme_preference: Rc<Cell<PortalColorSchemePreference>>,
) {
    let params = (PORTAL_APPEARANCE_NAMESPACE, PORTAL_COLOR_SCHEME_KEY).to_variant();
    proxy.call(
        "Read",
        Some(&params),
        gio::DBusCallFlags::NONE,
        PORTAL_THEME_READ_TIMEOUT_MS,
        None::<&gio::Cancellable>,
        move |result| {
            let Ok(response) = result else {
                return;
            };
            let Some(updated_preference) = portal_color_scheme_preference_from_response(&response)
            else {
                return;
            };
            sync_portal_color_scheme_preference_change(
                &state,
                &style_manager,
                system_prefers_dark.as_ref(),
                portal_color_scheme_preference.as_ref(),
                gnome_interface_settings.as_ref(),
                updated_preference,
            );
        },
    );
}

fn connect_portal_appearance_watch(
    proxy: &gio::DBusProxy,
    gnome_interface_settings: Option<gio::Settings>,
    state: State,
    style_manager: adw::StyleManager,
    system_prefers_dark: Rc<Cell<Option<bool>>>,
    portal_color_scheme_preference: Rc<Cell<PortalColorSchemePreference>>,
) -> Option<gio::SignalSubscription> {
    let connection = proxy.connection();
    Some(connection.subscribe_to_signal(
        Some(PORTAL_DESKTOP_SERVICE),
        Some(PORTAL_SETTINGS_INTERFACE),
        Some("SettingChanged"),
        Some(PORTAL_DESKTOP_PATH),
        Some(PORTAL_APPEARANCE_NAMESPACE),
        gio::DBusSignalFlags::NONE,
        move |signal| {
            let Some(updated_preference) = portal_setting_changed_preference(signal.parameters)
            else {
                return;
            };

            sync_portal_color_scheme_preference_change(
                &state,
                &style_manager,
                system_prefers_dark.as_ref(),
                portal_color_scheme_preference.as_ref(),
                gnome_interface_settings.as_ref(),
                updated_preference,
            );
        },
    ))
}

pub(crate) fn connect_gnome_appearance_watch(
    settings: &gio::Settings,
    state: State,
    style_manager: adw::StyleManager,
    system_prefers_dark: Rc<Cell<Option<bool>>>,
    portal_color_scheme_preference: Rc<Cell<PortalColorSchemePreference>>,
) -> glib::SignalHandlerId {
    settings.connect_changed(Some(GNOME_COLOR_SCHEME_KEY), move |settings, _| {
        let updated_preference =
            resolve_system_prefers_dark(portal_color_scheme_preference.get(), Some(settings));
        sync_system_prefers_dark_change(
            &state,
            &style_manager,
            system_prefers_dark.as_ref(),
            updated_preference,
        );
    })
}

pub(crate) fn ghostty_prefers_dark(
    scheme: app_config::ColorScheme,
    system_prefers_dark: Option<bool>,
    fallback_dark: bool,
) -> bool {
    match scheme {
        app_config::ColorScheme::Dark => true,
        app_config::ColorScheme::Light => false,
        app_config::ColorScheme::System => system_prefers_dark.unwrap_or(fallback_dark),
    }
}

pub(crate) fn sync_ghostty_color_scheme_for_config(
    style_manager: &adw::StyleManager,
    system_prefers_dark: Option<bool>,
    appearance: &app_config::AppearanceConfig,
) {
    let dark = ghostty_prefers_dark(
        appearance.ghostty_color_scheme,
        system_prefers_dark,
        style_manager.is_dark(),
    );
    crate::terminal::sync_color_scheme(dark);
}

pub(crate) fn apply_appearance(
    style_manager: &adw::StyleManager,
    system_prefers_dark: Option<bool>,
    appearance: &app_config::AppearanceConfig,
) {
    style_manager.set_color_scheme(adw_color_scheme_for(appearance.color_scheme));
    sync_ghostty_color_scheme_for_config(style_manager, system_prefers_dark, appearance);
}

pub(crate) fn make_on_config_changed(
    state: &State,
) -> Rc<dyn Fn(&app_config::AppConfig, &app_config::AppConfig)> {
    let state = state.clone();
    Rc::new(
        move |previous: &app_config::AppConfig, updated: &app_config::AppConfig| {
            let style_manager = adw::StyleManager::default();
            let system_prefers_dark = state.borrow().system_prefers_dark.get();
            apply_appearance(&style_manager, system_prefers_dark, &updated.appearance);
            if let Err(err) = app_config::save(updated) {
                state.borrow().config.borrow_mut().clone_from(previous);
                apply_appearance(&style_manager, system_prefers_dark, &previous.appearance);

                let detail = format!("Failed to save Limux settings: {err}");
                eprintln!("limux: {detail}");
                show_runtime_error(&state, "Failed to save settings", &detail);
            }
        },
    )
}
