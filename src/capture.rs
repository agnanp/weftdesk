use anyhow::{Context, Result, bail, ensure};
use tracing::warn;
use x11rb::connection::Connection;
use x11rb::protocol::xfixes;
use x11rb::protocol::xproto::{self, ImageFormat, ImageOrder, Window};
use x11rb::rust_connection::RustConnection;

/// One captured frame in X11's native byte order (B, G, R, unused) per pixel.
/// Kept as BGRA end to end so no per-pixel swap is needed before encoding.
pub struct RawFrame {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

pub trait CaptureBackend: Send {
    fn capture_frame(&mut self) -> Result<RawFrame>;
}

/// Captures the whole X11 root window (all monitors), matching the uinput
/// absolute-axis range. Honors `$DISPLAY`. Geometry is re-read every frame so a
/// resolution change does not break the session.
// shortcut: plain GetImage copies each frame over the X socket, upgrade to XShm if CPU-bound.
pub struct X11Backend {
    conn: RustConnection,
    root: Window,
    /// `XFixes` is needed to read the cursor sprite; without it the cursor is not drawn.
    cursor: bool,
}

impl X11Backend {
    pub fn connect() -> Result<Self> {
        if std::env::var("XDG_SESSION_TYPE").is_ok_and(|t| t == "wayland") {
            warn!(
                "Wayland session detected: only XWayland windows are visible. \
                 Log in with an X11 session for full capture."
            );
        }

        let (conn, screen_num) =
            x11rb::connect(None).context("failed to connect to X11 ($DISPLAY/$XAUTHORITY set?)")?;
        let setup = conn.setup();
        let screen = &setup.roots[screen_num];

        let bpp = setup
            .pixmap_formats
            .iter()
            .find(|f| f.depth == screen.root_depth)
            .map_or(0, |f| f.bits_per_pixel);
        if bpp != 32 || setup.image_byte_order != ImageOrder::LSB_FIRST {
            bail!("unsupported X11 pixel format (need 32bpp little-endian), got {bpp}bpp");
        }

        let root = screen.root;
        let cursor = xfixes::query_version(&conn, 4, 0)
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some();
        if !cursor {
            warn!("XFixes unavailable: the mouse cursor will not appear in the video");
        }

        Ok(Self { conn, root, cursor })
    }

    fn cursor_sprite(&self) -> Result<CursorSprite> {
        let c = xfixes::get_cursor_image(&self.conn)?.reply()?;
        Ok(CursorSprite {
            x: i32::from(c.x) - i32::from(c.xhot),
            y: i32::from(c.y) - i32::from(c.yhot),
            width: usize::from(c.width),
            argb: c.cursor_image,
        })
    }
}

impl CaptureBackend for X11Backend {
    fn capture_frame(&mut self) -> Result<RawFrame> {
        let geometry = xproto::get_geometry(&self.conn, self.root)?.reply()?;
        // H.264 4:2:0 needs even dimensions
        let (width, height) = (geometry.width & !1, geometry.height & !1);

        let img = xproto::get_image(
            &self.conn,
            ImageFormat::Z_PIXMAP,
            self.root,
            0,
            0,
            width,
            height,
            !0,
        )?
        .reply()?;

        let mut bgra = img.data;
        let (w, h) = (usize::from(width), usize::from(height));
        ensure!(
            bgra.len() == w * h * 4,
            "unexpected GetImage size {}",
            bgra.len()
        );

        if self.cursor {
            // A cursor read failing (e.g. mid-switch) just means one frame without it.
            if let Ok(sprite) = self.cursor_sprite() {
                composite_cursor(&mut bgra, w, h, &sprite);
            }
        }

        Ok(RawFrame {
            width: width.into(),
            height: height.into(),
            bgra,
        })
    }
}

/// Cursor sprite as `XFixes` reports it: premultiplied ARGB, positioned by its top-left corner.
struct CursorSprite {
    x: i32,
    y: i32,
    width: usize,
    argb: Vec<u32>,
}

/// Alpha-blends the premultiplied sprite onto a BGRA frame, clipping at the edges.
fn composite_cursor(bgra: &mut [u8], width: usize, height: usize, sprite: &CursorSprite) {
    if sprite.width == 0 {
        return;
    }
    for (i, &px) in sprite.argb.iter().enumerate() {
        let (row, col) = (i / sprite.width, i % sprite.width);
        let (Ok(col_i32), Ok(row_i32)) = (i32::try_from(col), i32::try_from(row)) else {
            continue;
        };
        let (Ok(x), Ok(y)) = (
            usize::try_from(sprite.x + col_i32),
            usize::try_from(sprite.y + row_i32),
        ) else {
            continue;
        };
        if x >= width || y >= height {
            continue;
        }

        let [alpha, red, green, blue] = px.to_be_bytes();
        let off = (y * width + x) * 4;
        for (dst, src) in bgra[off..off + 3].iter_mut().zip([blue, green, red]) {
            // premultiplied "over": out = src + dst * (1 - alpha)
            let behind = u16::from(*dst) * (255 - u16::from(alpha)) / 255;
            *dst = src.saturating_add(u8::try_from(behind).unwrap_or(u8::MAX));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Needs a running X server; skipped when $DISPLAY is unset.
    #[test]
    fn captures_even_sized_bgra_frame() {
        if std::env::var_os("DISPLAY").is_none() {
            return;
        }
        let mut cap = X11Backend::connect().unwrap();
        let f = cap.capture_frame().unwrap();
        assert_eq!(f.width % 2, 0);
        assert_eq!(f.height % 2, 0);
        assert_eq!(f.bgra.len(), (f.width * f.height * 4) as usize);
    }

    #[test]
    fn opaque_cursor_pixel_overwrites_frame() {
        let mut frame = vec![9u8; 4 * 2 * 4]; // 4x2
        let sprite = CursorSprite {
            x: 1,
            y: 0,
            width: 1,
            argb: vec![0xFFFF_0000],
        }; // red
        composite_cursor(&mut frame, 4, 2, &sprite);
        assert_eq!(frame[4..7], [0, 0, 255]); // B, G, R at (1, 0)
        assert_eq!(frame[0..3], [9, 9, 9]); // neighbours untouched
    }

    #[test]
    fn half_transparent_cursor_blends_over_background() {
        let mut frame = vec![255u8; 2 * 2 * 4];
        let sprite = CursorSprite {
            x: 0,
            y: 0,
            width: 1,
            argb: vec![0x8000_0000],
        }; // premultiplied black, a=128
        composite_cursor(&mut frame, 2, 2, &sprite);
        assert_eq!(frame[0..3], [127, 127, 127]);
    }

    #[test]
    fn cursor_outside_frame_is_clipped_not_a_panic() {
        let mut frame = vec![0u8; 2 * 2 * 4];
        let sprite = CursorSprite {
            x: -1,
            y: 1,
            width: 2,
            argb: vec![0xFFFF_FFFF; 4],
        };
        composite_cursor(&mut frame, 2, 2, &sprite);
        assert_eq!(frame[8..11], [255, 255, 255]); // (0, 1) is the one visible pixel
    }
}
