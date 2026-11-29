use core::fmt::Write;

use embedded_graphics::{
    geometry::Point,
    mono_font::{MonoTextStyle, ascii::FONT_6X10},
    pixelcolor::BinaryColor,
    prelude::*,
    primitives::{Circle, Line, PrimitiveStyle, PrimitiveStyleBuilder, Rectangle, Triangle},
    text::Text,
};
use heapless::String as HeaplessString;
use u8g2_fonts::{
    FontRenderer,
    fonts,
    types::{FontColor, HorizontalAlignment, VerticalPosition},
};

use chlorophyll_protocol::{light::Light, temperature::Temperature};

use crate::display::{DisplayState, PairingQr, SensorDisplay};

// Row layout: 3 rows of 40px each within the 122px-tall display.
// Icons occupy the left 30px; text starts at x=35.
const ROW_HEIGHT: i32 = 40;
const ICON_WIDTH: i32 = 30;
const TEXT_X: i32 = 35;
const ROW_BASELINES: [i32; 3] = [35, 75, 115];
const COMPACT_ROW_BASELINES: [i32; 3] = [33, 73, 113];
const QR_REGION_X: i32 = 140;
const QR_REGION_WIDTH: i32 = 110;

/// A 250×122 binary-color (black & white) display.
///
/// Wraps any `DrawTarget<Color = BinaryColor>` — on-device this will be
/// `ssd1680::graphics::Display2in13`; in host tests it can be a
/// `SimulatorDisplay`.
pub struct Display250x122Binary<D: DrawTarget<Color = BinaryColor>> {
    /// The underlying draw target.  Public so the caller can access
    /// display-specific methods (e.g. `.buffer()` for pushing to ssd1680).
    pub inner: D,
}

impl<D: DrawTarget<Color = BinaryColor>> Display250x122Binary<D> {
    pub fn new(inner: D) -> Self {
        Self { inner }
    }
}

impl<D: DrawTarget<Color = BinaryColor>> SensorDisplay for Display250x122Binary<D> {
    type Error = D::Error;

    fn render(&mut self, state: &DisplayState) -> Result<(), Self::Error> {
        render_frame(&mut self.inner, state)
    }
}

// ── Rendering ─────────────────────────────────────────────────────────────────

fn render_frame<D: DrawTarget<Color = BinaryColor>>(
    display: &mut D,
    state: &DisplayState,
) -> Result<(), D::Error> {
    display.fill_solid(&display.bounding_box(), BinaryColor::On)?;

    let compact = state.pairing_qr.is_some();
    let font = if compact {
        FontRenderer::new::<fonts::u8g2_font_helvB18_tf>()
    } else {
        FontRenderer::new::<fonts::u8g2_font_helvB24_tf>()
    };
    let baselines = if compact {
        COMPACT_ROW_BASELINES
    } else {
        ROW_BASELINES
    };
    let color = FontColor::Transparent(BinaryColor::Off);
    let mut msg: HeaplessString<32> = HeaplessString::new();

    // Row 0 — temperature
    draw_thermometer(display, Point::new(3, ROW_BASELINES[0] - ROW_HEIGHT + 2))?;
    match &state.temperature {
        Some(t) => { let _ = write!(msg, "{:.1}F", t.get_as_f()); }
        None    => { let _ = write!(msg, "--F"); }
    }
    font.render_aligned(msg.as_str(), Point::new(TEXT_X, baselines[0]),
        VerticalPosition::Baseline, HorizontalAlignment::Left, color, display).ok();

    // Row 1 — humidity
    msg.clear();
    draw_droplet(display, Point::new(3, ROW_BASELINES[1] - ROW_HEIGHT + 2))?;
    match &state.humidity {
        Some(h) => { let _ = write!(msg, "{:.1}%", h.percent()); }
        None    => { let _ = write!(msg, "--%"); }
    }
    font.render_aligned(msg.as_str(), Point::new(TEXT_X, baselines[1]),
        VerticalPosition::Baseline, HorizontalAlignment::Left, color, display).ok();

    // Row 2 — lux
    msg.clear();
    draw_sun(display, Point::new(3, ROW_BASELINES[2] - ROW_HEIGHT + 2))?;
    match &state.lux {
        Some(l) => { let _ = write!(msg, "{:.0}lx", l.get_as_lux()); }
        None    => { let _ = write!(msg, "--lx"); }
    }
    font.render_aligned(msg.as_str(), Point::new(TEXT_X, baselines[2]),
        VerticalPosition::Baseline, HorizontalAlignment::Left, color, display).ok();

    if state.watchdog_reset {
        let (rect_pos, rect_size, text_pos) = if compact {
            // Keep the banner out of the QR region on the right and Row 0 text below y=15.
            (Point::new(35, 0), Size::new(48, 11), Point::new(38, 9))
        } else {
            (Point::new(170, 0), Size::new(80, 12), Point::new(173, 10))
        };
        Rectangle::new(rect_pos, rect_size)
            .into_styled(FILLED)
            .draw(display)?;
        Text::new(
            "WDT RST",
            text_pos,
            MonoTextStyle::new(&FONT_6X10, BinaryColor::On),
        )
        .draw(display)?;
    }

    if let Some(qr) = &state.pairing_qr {
        draw_pairing_qr(display, qr)?;
    }

    Ok(())
}

fn draw_pairing_qr<D: DrawTarget<Color = BinaryColor>>(
    display: &mut D,
    qr: &PairingQr,
) -> Result<(), D::Error> {
    let size = i32::from(qr.size());
    if size <= 0 {
        return Ok(());
    }

    let scale = (96 / size).clamp(1, 3);
    let module_px = u32::try_from(scale).unwrap_or(1);
    let side_px = size * scale;
    let qr_x = QR_REGION_X + (QR_REGION_WIDTH - side_px) / 2;
    let qr_y = 10 + (87 - side_px) / 2;

    for my in 0..qr.size() {
        for mx in 0..qr.size() {
            if qr.module(mx, my) {
                Rectangle::new(
                    Point::new(
                        qr_x + i32::from(mx) * scale,
                        qr_y + i32::from(my) * scale,
                    ),
                    Size::new(module_px, module_px),
                )
                .into_styled(FILLED)
                .draw(display)?;
            }
        }
    }

    let code = qr.pairing_code();
    let code_w = i32::try_from(code.len()).unwrap_or(0) * 6;
    let code_x = qr_x + (side_px - code_w) / 2;
    Text::new(
        code,
        Point::new(code_x, 116),
        MonoTextStyle::new(&FONT_6X10, BinaryColor::Off),
    )
    .draw(display)?;

    Ok(())
}

// ── Icons ─────────────────────────────────────────────────────────────────────

const FILLED: PrimitiveStyle<BinaryColor> =
    PrimitiveStyleBuilder::new().fill_color(BinaryColor::Off).build();
const STROKE1: PrimitiveStyle<BinaryColor> = PrimitiveStyleBuilder::new()
    .stroke_color(BinaryColor::Off)
    .stroke_width(1)
    .build();

/// Thermometer: thin tube (rect) + bulb (circle) at the bottom.
fn draw_thermometer<D: DrawTarget<Color = BinaryColor>>(
    display: &mut D,
    top_left: Point,
) -> Result<(), D::Error> {
    let x = top_left.x + (ICON_WIDTH / 2) - 3;
    let y = top_left.y;
    Rectangle::new(Point::new(x, y), Size::new(6, 22))
        .into_styled(STROKE1)
        .draw(display)?;
    Rectangle::new(Point::new(x + 1, y + 15), Size::new(4, 7))
        .into_styled(FILLED)
        .draw(display)?;
    Circle::new(Point::new(x - 3, y + 20), 12)
        .into_styled(FILLED)
        .draw(display)?;
    Ok(())
}

/// Water droplet: filled teardrop (triangle tip-up + circle base).
fn draw_droplet<D: DrawTarget<Color = BinaryColor>>(
    display: &mut D,
    top_left: Point,
) -> Result<(), D::Error> {
    let cx = top_left.x + ICON_WIDTH / 2;
    let y = top_left.y;
    Triangle::new(
        Point::new(cx, y),
        Point::new(cx - 8, y + 18),
        Point::new(cx + 8, y + 18),
    )
    .into_styled(FILLED)
    .draw(display)?;
    Circle::new(Point::new(cx - 8, y + 14), 16)
        .into_styled(FILLED)
        .draw(display)?;
    Ok(())
}

/// Sun: filled circle core + 8 short radiating lines.
fn draw_sun<D: DrawTarget<Color = BinaryColor>>(
    display: &mut D,
    top_left: Point,
) -> Result<(), D::Error> {
    let cx = top_left.x + ICON_WIDTH / 2;
    let cy = top_left.y + 16;
    Circle::new(Point::new(cx - 6, cy - 6), 12)
        .into_styled(FILLED)
        .draw(display)?;
    let rays: [(i32, i32, i32, i32); 8] = [
        (0, -9, 0, -14),
        (6, -6, 10, -10),
        (9, 0, 14, 0),
        (6, 6, 10, 10),
        (0, 9, 0, 14),
        (-6, 6, -10, 10),
        (-9, 0, -14, 0),
        (-6, -6, -10, -10),
    ];
    for (dx0, dy0, dx1, dy1) in rays {
        Line::new(
            Point::new(cx + dx0, cy + dy0),
            Point::new(cx + dx1, cy + dy1),
        )
        .into_styled(STROKE1)
        .draw(display)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use chlorophyll_protocol::{humidity::RelativeHumidity, light::Lux, temperature::Celsius};
    use embedded_graphics_simulator::SimulatorDisplay;

    use super::*;

    fn has_dark_pixel(
        display: &SimulatorDisplay<BinaryColor>,
        xs: core::ops::Range<i32>,
        ys: core::ops::Range<i32>,
    ) -> bool {
        for y in ys {
            for x in xs.clone() {
                if display.get_pixel(Point::new(x, y)) == BinaryColor::Off {
                    return true;
                }
            }
        }
        false
    }

    #[test]
    fn full_screen_layout_leaves_right_margin_clear_without_qr() {
        let mut display = Display250x122Binary::new(
            SimulatorDisplay::<BinaryColor>::new(Size::new(250, 122)),
        );
        let state = DisplayState {
            temperature: Some(Celsius::new(22.5)),
            humidity: Some(RelativeHumidity::new(45.1)),
            lux: Some(Lux::new(847.0)),
            watchdog_reset: false,
            pairing_qr: None,
        };

        display.render(&state).unwrap();

        assert!(has_dark_pixel(&display.inner, 35..135, 10..118));
        assert!(!has_dark_pixel(&display.inner, 151..238, 0..122));
    }

    #[test]
    fn side_by_side_qr_preserves_quiet_zone_and_sensor_data() {
        let mut display = Display250x122Binary::new(
            SimulatorDisplay::<BinaryColor>::new(Size::new(250, 122)),
        );
        let qr = PairingQr::from_modules(29, "3497-011-2332", |x, y| {
            x == 0 || y == 0 || x == 28 || y == 28 || (x + y) % 2 == 0
        })
        .unwrap();
        let state = DisplayState {
            temperature: Some(Celsius::new(-24.6)),
            humidity: Some(RelativeHumidity::new(100.0)),
            lux: Some(Lux::new(12345.0)),
            watchdog_reset: true,
            pairing_qr: Some(qr),
        };

        display.render(&state).unwrap();

        assert!(!has_dark_pixel(&display.inner, 140..151, 0..107));
        assert!(!has_dark_pixel(&display.inner, 238..250, 0..122));
        assert!(!has_dark_pixel(&display.inner, 151..238, 0..10));
        assert!(!has_dark_pixel(&display.inner, 151..238, 97..107));

        assert!(has_dark_pixel(&display.inner, 151..238, 10..97));
        assert!(has_dark_pixel(&display.inner, 155..233, 108..119));
        assert!(has_dark_pixel(&display.inner, 35..135, 12..116));
    }
}
