//! Shared semantic colours for the hand-painted controls that remain around
//! the shadcn-egui component and style layer.
//!
//! The palette is always read from the theme installed on the egui context so
//! a preset or light/dark change moves every migrated surface together.

use eframe::egui::{Color32, Context, Ui};

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Tokens {
    pub background: Color32,
    pub sidebar: Color32,
    pub foreground: Color32,
    pub card: Color32,
    pub card_foreground: Color32,
    pub popover: Color32,
    pub popover_foreground: Color32,
    pub primary: Color32,
    pub primary_foreground: Color32,
    pub secondary: Color32,
    pub secondary_foreground: Color32,
    pub muted: Color32,
    pub muted_foreground: Color32,
    pub accent: Color32,
    pub accent_foreground: Color32,
    pub destructive: Color32,
    pub destructive_foreground: Color32,
    pub border: Color32,
    pub input: Color32,
    pub ring: Color32,
    pub chart: [Color32; 5],
}

impl Tokens {
    pub(crate) fn from_context(ctx: &Context) -> Self {
        let theme = shadcn_egui::Theme::current(ctx);
        let palette = theme.palette();
        Self {
            background: palette.background,
            // shadcn's neutral sidebar is the same near-white as primary text on black.
            sidebar: palette.primary_foreground,
            foreground: palette.foreground,
            card: palette.card,
            card_foreground: palette.card_foreground,
            popover: palette.popover,
            popover_foreground: palette.popover_foreground,
            primary: palette.primary,
            primary_foreground: palette.primary_foreground,
            secondary: palette.secondary,
            secondary_foreground: palette.secondary_foreground,
            muted: palette.muted,
            muted_foreground: palette.muted_foreground,
            accent: palette.accent,
            accent_foreground: palette.accent_foreground,
            destructive: palette.destructive,
            destructive_foreground: palette.destructive_foreground,
            border: palette.border,
            input: palette.input,
            ring: palette.ring,
            chart: palette.chart,
        }
    }

    pub(crate) fn control_hover(self) -> Color32 {
        blend(self.secondary, self.foreground, 0.03)
    }

    pub(crate) fn control(self) -> Color32 {
        self.secondary
    }

    pub(crate) fn control_pressed(self) -> Color32 {
        blend(self.secondary, self.foreground, 0.14)
    }

    pub(crate) fn primary_hover(self) -> Color32 {
        blend(self.primary, self.primary_foreground, 0.10)
    }

    pub(crate) fn primary_pressed(self) -> Color32 {
        blend(self.primary, self.foreground, 0.55)
    }

    pub(crate) fn selected_unfocused(self) -> Color32 {
        blend(self.background, self.foreground, 0.12)
    }

    pub(crate) fn selection_fill(self) -> Color32 {
        // egui uses this surface for selectable menu rows as well as text
        // selections, so the tint must work with normal as well as selected ink.
        self.menu_active()
    }

    /// A quiet row tint for narrow workspaces where a full-width selection
    /// would otherwise dominate the content surface.
    pub(crate) fn compact_selected(self) -> Color32 {
        blend(self.background, self.foreground, 0.055)
    }

    pub(crate) fn menu_hover(self) -> Color32 {
        self.accent
    }

    /// One path of related selections: navigation, table, then detail.
    pub(crate) fn menu_active(self) -> Color32 {
        blend(self.background, self.foreground, 0.10)
    }

    pub(crate) fn table_heading(self) -> Color32 {
        self.sidebar
    }

    pub(crate) fn row_rule(self) -> Color32 {
        blend(self.background, self.border, 0.62)
    }

    /// The title on an active menu row uses the paired foreground token.
    pub(crate) fn menu_ink(self, selected: bool) -> Color32 {
        if selected {
            self.accent_foreground
        } else {
            self.foreground
        }
    }

    pub(crate) fn warning_surface(self) -> Color32 {
        blend(self.background, WARNING, 0.10)
    }

    pub(crate) fn warning_border(self) -> Color32 {
        blend(self.background, WARNING, 0.45)
    }

    pub(crate) fn success(self) -> Color32 {
        SUCCESS
    }

    pub(crate) fn success_surface(self) -> Color32 {
        blend(self.background, SUCCESS, 0.10)
    }

    pub(crate) fn destructive_surface(self) -> Color32 {
        // Keep small deletion labels readable with the unmodified shadcn red.
        blend(self.background, self.destructive, 0.025)
    }
}

// shadcn's semantic palette has destructive and primary roles but no success
// or warning role. Keep those two application-level status inks here so the
// rest of the UI has one place to consult for colour.
pub(crate) const SUCCESS: Color32 = Color32::from_rgb(8, 106, 79);
pub(crate) const WARNING: Color32 = Color32::from_rgb(146, 80, 9);

fn blend(from: Color32, to: Color32, amount: f32) -> Color32 {
    let amount = amount.clamp(0.0, 1.0);
    let mix = |a: u8, b: u8| -> u8 { (a as f32 + (b as f32 - a as f32) * amount).round() as u8 };
    Color32::from_rgb(
        mix(from.r(), to.r()),
        mix(from.g(), to.g()),
        mix(from.b(), to.b()),
    )
}

pub(crate) trait ThemeTokens {
    fn tokens(&self) -> Tokens;
}

/// The token set of the current pass.
///
/// Building it reads the shadcn theme (a clone of the style, both palettes
/// and the metrics) and blends a dozen derived roles. Pages ask for it per
/// row and per cell — hundreds of times a frame — so the result is memoised
/// in egui's temp store for the duration of the pass and invalidated when
/// `install_style` applies a theme.
#[derive(Clone, Copy)]
struct CachedTokens {
    pass: u64,
    tokens: Tokens,
}

fn cached_tokens_id() -> eframe::egui::Id {
    eframe::egui::Id::new("young-router-tokens-cache")
}

pub(crate) fn tokens_for_pass(ctx: &Context) -> Tokens {
    let pass = ctx.cumulative_pass_nr();
    if let Some(cached) = ctx.data(|data| data.get_temp::<CachedTokens>(cached_tokens_id()))
        && cached.pass == pass
    {
        return cached.tokens;
    }
    let tokens = Tokens::from_context(ctx);
    ctx.data_mut(|data| {
        data.insert_temp(cached_tokens_id(), CachedTokens { pass, tokens });
    });
    tokens
}

/// Drop the pass cache after the installed theme changed.
pub(crate) fn invalidate_tokens_cache(ctx: &Context) {
    ctx.data_mut(|data| data.remove::<CachedTokens>(cached_tokens_id()));
}

impl ThemeTokens for Context {
    fn tokens(&self) -> Tokens {
        tokens_for_pass(self)
    }
}

impl ThemeTokens for Ui {
    fn tokens(&self) -> Tokens {
        tokens_for_pass(self.ctx())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn luminance(color: Color32) -> f32 {
        let [r, g, b, _] = eframe::egui::Rgba::from(color).to_array();
        r * 0.2126 + g * 0.7152 + b * 0.0722
    }

    #[test]
    fn small_labels_and_status_text_remain_legible() {
        let ctx = Context::default();
        crate::install_style(&ctx);
        let t = ctx.tokens();
        for (ink, surface) in [
            (t.foreground, t.background),
            (t.muted_foreground, t.sidebar),
            (t.muted_foreground, t.table_heading()),
            (t.accent_foreground, t.menu_active()),
            (t.primary, t.menu_active()),
            (t.primary_foreground, t.primary),
            (t.primary_foreground, t.primary_hover()),
            (t.primary_foreground, t.primary_pressed()),
            (t.success(), t.success_surface()),
            (WARNING, t.warning_surface()),
            (t.destructive, t.destructive_surface()),
        ] {
            let a = luminance(ink) + 0.05;
            let b = luminance(surface) + 0.05;
            assert!(a.max(b) / a.min(b) >= 4.5, "{ink:?} on {surface:?}");
        }
    }
}
