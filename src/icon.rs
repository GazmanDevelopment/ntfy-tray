//! The program's icon, drawn in code so there is no image file to ship: a bell on a teal disc,
//! with a small coloured dot when something needs attention.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IconState {
    /// Connected, nothing new.
    Normal,
    /// Unread messages.
    Unread,
    /// A server cannot be reached or refused the sign-in.
    Problem,
    /// Notifications are paused.
    Paused,
}

const TEAL: [u8; 3] = [15, 118, 110];
const GREY: [u8; 3] = [107, 114, 128];
const RED: [u8; 3] = [220, 38, 38];
const AMBER: [u8; 3] = [245, 158, 11];
const WHITE: [u8; 3] = [255, 255, 255];

fn in_circle(x: f32, y: f32, cx: f32, cy: f32, r: f32) -> bool {
    (x - cx).powi(2) + (y - cy).powi(2) <= r * r
}

fn in_bell(x: f32, y: f32) -> bool {
    // dome
    if y <= 0.46 && in_circle(x, y, 0.5, 0.46, 0.21) {
        return true;
    }
    // flared body
    if (0.46..=0.66).contains(&y) {
        let t = (y - 0.46) / 0.20;
        let half = 0.21 + 0.09 * t;
        if (x - 0.5).abs() <= half {
            return true;
        }
    }
    // rim
    if (0.65..=0.71).contains(&y) && (0.2..=0.8).contains(&x) {
        return true;
    }
    // top knob and clapper
    in_circle(x, y, 0.5, 0.2, 0.045) || in_circle(x, y, 0.5, 0.78, 0.065)
}

/// Straight (non-premultiplied) RGBA, `size` x `size`, anti-aliased by sampling each pixel 4 x 4 times.
pub fn rgba(state: IconState, size: u32) -> Vec<u8> {
    let disc = if state == IconState::Paused { GREY } else { TEAL };
    let dot = match state {
        IconState::Unread => Some(RED),
        IconState::Problem => Some(AMBER),
        _ => None,
    };
    let n = 4;
    let mut out = Vec::with_capacity((size * size * 4) as usize);
    for py in 0..size {
        for px in 0..size {
            let (mut r, mut g, mut b, mut a) = (0f32, 0f32, 0f32, 0f32);
            for sy in 0..n {
                for sx in 0..n {
                    let x = (px as f32 + (sx as f32 + 0.5) / n as f32) / size as f32;
                    let y = (py as f32 + (sy as f32 + 0.5) / n as f32) / size as f32;
                    let colour = if dot.is_some() && in_circle(x, y, 0.76, 0.24, 0.17) {
                        dot
                    } else if dot.is_some() && in_circle(x, y, 0.76, 0.24, 0.215) {
                        Some(WHITE)
                    } else if !in_circle(x, y, 0.5, 0.5, 0.49) {
                        None
                    } else if in_bell(x, y) {
                        Some(WHITE)
                    } else {
                        Some(disc)
                    };
                    if let Some(c) = colour {
                        r += c[0] as f32;
                        g += c[1] as f32;
                        b += c[2] as f32;
                        a += 1.0;
                    }
                }
            }
            if a == 0.0 {
                out.extend_from_slice(&[0, 0, 0, 0]);
            } else {
                let samples = (n * n) as f32;
                out.extend_from_slice(&[(r / a) as u8, (g / a) as u8, (b / a) as u8, (255.0 * a / samples) as u8]);
            }
        }
    }
    out
}

pub fn png(state: IconState, size: u32) -> anyhow::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut bytes, size, size);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        let mut w = enc.write_header()?;
        w.write_image_data(&rgba(state, size))?;
    }
    Ok(bytes)
}

pub fn tray_icon(state: IconState) -> anyhow::Result<tray_icon::Icon> {
    tray_icon::Icon::from_rgba(rgba(state, 32), 32, 32).map_err(|e| anyhow::anyhow!("cannot build the tray icon: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pixel(buf: &[u8], size: u32, x: u32, y: u32) -> [u8; 4] {
        let i = ((y * size + x) * 4) as usize;
        [buf[i], buf[i + 1], buf[i + 2], buf[i + 3]]
    }

    #[test]
    fn the_icon_has_the_right_size_and_a_transparent_corner() {
        let b = rgba(IconState::Normal, 32);
        assert_eq!(b.len(), 32 * 32 * 4);
        assert_eq!(pixel(&b, 32, 0, 0)[3], 0);
        assert_eq!(pixel(&b, 32, 16, 28)[3], 255);
    }

    #[test]
    fn each_state_looks_different_and_only_the_attention_states_have_a_dot() {
        let normal = rgba(IconState::Normal, 32);
        let unread = rgba(IconState::Unread, 32);
        let problem = rgba(IconState::Problem, 32);
        let paused = rgba(IconState::Paused, 32);
        assert_ne!(normal, unread);
        assert_ne!(unread, problem);
        assert_ne!(normal, paused);
        // top right, where the dot is
        assert_eq!(&pixel(&unread, 32, 24, 8)[..3], &RED);
        assert_eq!(&pixel(&problem, 32, 24, 8)[..3], &AMBER);
        assert_ne!(&pixel(&normal, 32, 24, 8)[..3], &RED);
    }

    #[test]
    fn it_encodes_as_a_png_for_the_notification_icon() {
        let p = png(IconState::Normal, 64).unwrap();
        assert_eq!(&p[..8], b"\x89PNG\r\n\x1a\n");
        assert!(tray_icon(IconState::Normal).is_ok());
    }
}
