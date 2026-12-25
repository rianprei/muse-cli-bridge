//! Meta/Facebook palettes from `muse-tui/src/theme.ts`, as ratatui colors.

use ratatui::style::Color;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ThemeName {
    #[default]
    Dark,
    Light,
}

impl ThemeName {
    pub fn next(self) -> Self {
        match self {
            ThemeName::Dark => ThemeName::Light,
            ThemeName::Light => ThemeName::Dark,
        }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            ThemeName::Dark => "dark",
            ThemeName::Light => "light",
        }
    }
    pub fn palette(self) -> Palette {
        match self {
            ThemeName::Dark => DARK,
            ThemeName::Light => LIGHT,
        }
    }
}

const fn rgb(hex: u32) -> Color {
    Color::Rgb((hex >> 16) as u8, (hex >> 8) as u8, hex as u8)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Palette {
    pub bg: Color,
    pub surface: Color,
    pub card: Color,
    pub raised: Color,
    pub hover: Color,
    pub divider: Color,
    pub text: Color,
    pub text_soft: Color,
    pub text_muted: Color,
    pub text_faint: Color,
    pub meta_blue: Color,
    pub fb_blue: Color,
    pub messenger: Color,
    pub link: Color,
    pub purple: Color,
    pub pink: Color,
    pub green: Color,
    pub red: Color,
    pub yellow: Color,
    pub user_bubble: Color,
    pub user_text: Color,
    pub selection: Color,
    pub white: Color,
}

pub const DARK: Palette = Palette {
    bg: rgb(0x101113),
    surface: rgb(0x18191a),
    card: rgb(0x242526),
    raised: rgb(0x3a3b3c),
    hover: rgb(0x4e4f50),
    divider: rgb(0x3e4042),
    text: rgb(0xe4e6eb),
    text_soft: rgb(0xb0b3b8),
    text_muted: rgb(0x8a8d91),
    text_faint: rgb(0x65676b),
    meta_blue: rgb(0x0866ff),
    fb_blue: rgb(0x1877f2),
    messenger: rgb(0x0084ff),
    link: rgb(0x4599ff),
    purple: rgb(0xa033ff),
    pink: rgb(0xff5c87),
    green: rgb(0x31a24c),
    red: rgb(0xf02849),
    yellow: rgb(0xf7b928),
    user_bubble: rgb(0x0866ff),
    user_text: rgb(0xffffff),
    selection: rgb(0x263951),
    white: rgb(0xffffff),
};

pub const LIGHT: Palette = Palette {
    bg: rgb(0xf0f2f5),
    surface: rgb(0xffffff),
    card: rgb(0xffffff),
    raised: rgb(0xe4e6eb),
    hover: rgb(0xd8dadf),
    divider: rgb(0xdadde1),
    text: rgb(0x050505),
    text_soft: rgb(0x4e4f50),
    text_muted: rgb(0x65676b),
    text_faint: rgb(0x8a8d91),
    meta_blue: rgb(0x0866ff),
    fb_blue: rgb(0x1877f2),
    messenger: rgb(0x0064e1),
    link: rgb(0x0b62d6),
    purple: rgb(0x8e44ad),
    pink: rgb(0xd6336c),
    green: rgb(0x1e7e34),
    red: rgb(0xd32f45),
    yellow: rgb(0x9a6b00),
    user_bubble: rgb(0x0866ff),
    user_text: rgb(0xffffff),
    selection: rgb(0xdce8ff),
    white: rgb(0xffffff),
};

/// Meta AI ring: blue -> violet -> pink, shared by both modes.
pub const GRADIENT: [Color; 6] = [
    rgb(0x0064e0),
    rgb(0x0082fb),
    rgb(0x5b5bff),
    rgb(0xa033ff),
    rgb(0xd63cc8),
    rgb(0xff5c87),
];

fn components(c: Color) -> (f32, f32, f32) {
    match c {
        Color::Rgb(r, g, b) => (r as f32, g as f32, b as f32),
        _ => (0.0, 0.0, 0.0),
    }
}

pub fn mix(a: Color, b: Color, t: f32) -> Color {
    let (ar, ag, ab) = components(a);
    let (br, bg, bb) = components(b);
    let lerp = |x: f32, y: f32| (x + (y - x) * t).round().clamp(0.0, 255.0) as u8;
    Color::Rgb(lerp(ar, br), lerp(ag, bg), lerp(ab, bb))
}

/// Sample the gradient at t in [0, 1]; values outside wrap around.
pub fn gradient_at(t: f32) -> Color {
    let u = ((t % 1.0) + 1.0) % 1.0;
    let pos = u * (GRADIENT.len() - 1) as f32;
    let i = (pos.floor() as usize).min(GRADIENT.len() - 2);
    mix(GRADIENT[i], GRADIENT[i + 1], pos - i as f32)
}

/// Ping-pong sample so looping animations never jump pink -> blue.
pub fn gradient_wave(t: f32) -> Color {
    let u = ((t % 1.0) + 1.0) % 1.0;
    gradient_at(if u < 0.5 { u * 2.0 } else { 2.0 - u * 2.0 })
}
