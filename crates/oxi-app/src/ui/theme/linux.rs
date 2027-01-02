//! winit 0.30 supplies no system theme on X11 or Wayland. Listen to the
//! desktop settings portal off the event loop, including while a fixed
//! scheme is selected, so switching back to System is instantaneous.
use eframe::egui::{Context, Id, RawInput, Theme};
use zbus::{
    blocking::{Connection, Proxy},
    zvariant::OwnedValue,
};

const APPEARANCE: &str = "org.freedesktop.appearance";
const KEY: &str = "color-scheme";

fn id() -> Id {
    Id::unique("desktop-color-scheme")
}

fn update(ctx: &Context, value: OwnedValue) {
    // ReadOne returns a variant, the older Read nests another variant.
    let scheme = match value.downcast_ref::<u32>() {
        Ok(1) => Theme::Dark,
        // A neutral desktop preference (0) uses the standard light palette.
        Ok(0 | 2) => Theme::Light,
        _ => return,
    };
    ctx.data_mut(|d| d.insert_temp(id(), scheme));
    ctx.request_repaint();
}

fn listen(ctx: &Context) -> zbus::Result<()> {
    let bus = Connection::session()?;
    let proxy = Proxy::new(
        &bus,
        "org.freedesktop.portal.Desktop",
        "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.Settings",
    )?;
    // Subscribe before reading to avoid losing a change during startup.
    let changes = proxy.receive_signal_with_args("SettingChanged", &[(0, APPEARANCE), (1, KEY)])?;
    let args = (APPEARANCE, KEY);
    if let Ok(value) = proxy
        .call("ReadOne", &args)
        .or_else(|_| proxy.call("Read", &args))
    {
        update(ctx, value);
    }
    for message in changes {
        if let Ok((_, _, value)) = message.body().deserialize::<(String, String, OwnedValue)>() {
            update(ctx, value);
        }
    }
    Ok(())
}

pub fn start(ctx: &Context) {
    let ctx = ctx.clone();
    // A portal is optional on minimal desktops. Keep egui's native fallback.
    let _ = std::thread::Builder::new()
        .name("desktop-theme".into())
        .spawn(move || {
            let _ = listen(&ctx);
        });
}

pub fn supply_theme(ctx: &Context, input: &mut RawInput) {
    if input.system_theme.is_none() {
        input.system_theme = ctx.data(|d| d.get_temp(id()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::ThemeChoice;
    use crate::ui::theme::apply_choice;

    #[test]
    fn follows_portal_without_overriding_explicit_choices() {
        let ctx = Context::default();
        let frame = |choice, scheme: u32| {
            apply_choice(&ctx, choice);
            update(&ctx, scheme.into());
            let mut input = RawInput::default();
            supply_theme(&ctx, &mut input);
            ctx.run_ui(input, |_| {}).textures_delta.clear();
            ctx.theme()
        };
        assert_eq!(frame(ThemeChoice::System, 1), Theme::Dark);
        assert_eq!(frame(ThemeChoice::System, 2), Theme::Light);
        assert_eq!(frame(ThemeChoice::Dark, 0), Theme::Dark);
        assert_eq!(frame(ThemeChoice::Light, 1), Theme::Light);
        assert_eq!(frame(ThemeChoice::System, 0), Theme::Light);
    }
}
