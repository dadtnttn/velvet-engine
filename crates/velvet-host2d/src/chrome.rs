//! A window's own title strip, for a game that dresses its window to the edge (see
//! [`crate::HostConfig::chrome_height`]). The system's frame goes, and the host keeps a strip of that height above the
//! picture: three buttons at its right (minimise, maximise or restore, close), and the rest of it to drag the window
//! by (two quick presses maximise or restore it). The host lays the strip out, follows the pointer over it and does
//! what its buttons say; the game only paints it ([`crate::Game2D::paint_chrome`]), or leaves it to a plain default.
//! The window's edges still resize it. Fullscreen has no strip.

use velvet_canvas::{Canvas, Color, Fill, Point, Rect, StrokeStyle};
use winit::window::{CursorIcon, ResizeDirection};

/// One of the strip's buttons.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ChromeButton {
    Minimize,
    Maximize,
    Close,
}

impl ChromeButton {
    /// The three, left to right.
    pub const ALL: [ChromeButton; 3] = [
        ChromeButton::Minimize,
        ChromeButton::Maximize,
        ChromeButton::Close,
    ];

    fn index(self) -> usize {
        match self {
            ChromeButton::Minimize => 0,
            ChromeButton::Maximize => 1,
            ChromeButton::Close => 2,
        }
    }
}

/// What the strip shows now: the game paints it from this.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ChromeState {
    /// The strip's size as it is painted (logical: the system's scale undone) and in window pixels.
    pub width: f32,
    pub height: f32,
    pub pixel_width: u32,
    pub pixel_height: u32,
    /// Each button's width (logical). They stand at the strip's right end, close last.
    pub button_width: f32,
    /// The button under the pointer, and the one held down (it acts if it is let go over itself).
    pub hover: Option<ChromeButton>,
    pub pressed: Option<ChromeButton>,
    /// The window fills the screen's work area (the middle button restores it).
    pub maximized: bool,
    /// The window is the one in use (a strip may dim when it is not).
    pub focused: bool,
}

impl ChromeState {
    /// Where a button is on the strip (logical).
    pub fn button_rect(&self, button: ChromeButton) -> Rect {
        let x = self.width - (3 - button.index()) as f32 * self.button_width;
        Rect::new(x, 0.0, self.button_width, self.height)
    }

    /// The button at `x` (logical) on the strip, or None on the part that drags the window.
    pub fn button_at(&self, x: f32) -> Option<ChromeButton> {
        ChromeButton::ALL.into_iter().find(|b| {
            let r = self.button_rect(*b);
            x >= r.x && x < r.x + r.w
        })
    }

    /// A blank canvas the strip's size, to paint it on.
    pub fn canvas(&self) -> Canvas {
        Canvas::with_pixels(
            self.width,
            self.height,
            self.pixel_width.max(1),
            self.pixel_height.max(1),
        )
    }
}

/// The usual mark of a button, `size` across, centred on `centre`: a dash, a square (two, overlapping, to restore a
/// maximised window) or a cross.
pub fn glyph(
    c: &mut Canvas,
    button: ChromeButton,
    maximized: bool,
    centre: Point,
    size: f32,
    stroke: &StrokeStyle,
) {
    let h = size / 2.0;
    let (x, y) = (centre.x, centre.y);
    match button {
        ChromeButton::Minimize => c.line(Point::new(x - h, y), Point::new(x + h, y), stroke),
        ChromeButton::Maximize if maximized => {
            let s = size * 0.78;
            let o = size - s;
            let back = Rect::new(x - h + o, y - h, s, s);
            let front = Rect::new(x - h, y - h + o, s, s);
            c.line(
                Point::new(back.x, back.y + o),
                Point::new(back.x, back.y),
                stroke,
            );
            c.line(
                Point::new(back.x, back.y),
                Point::new(back.x + back.w, back.y),
                stroke,
            );
            c.line(
                Point::new(back.x + back.w, back.y),
                Point::new(back.x + back.w, back.y + back.h),
                stroke,
            );
            c.line(
                Point::new(back.x + back.w, back.y + back.h),
                Point::new(front.x + front.w, back.y + back.h),
                stroke,
            );
            c.stroke_round_rect(front, 1.0, stroke);
        }
        ChromeButton::Maximize => {
            c.stroke_round_rect(Rect::new(x - h, y - h, size, size), 1.0, stroke);
        }
        ChromeButton::Close => {
            c.line(Point::new(x - h, y - h), Point::new(x + h, y + h), stroke);
            c.line(Point::new(x - h, y + h), Point::new(x + h, y - h), stroke);
        }
    }
}

/// The plain strip, for a game that does not paint its own: dark, with thin light marks, red under the pointer on
/// close.
pub fn paint_default(state: &ChromeState) -> Canvas {
    let mut c = state.canvas();
    c.fill_rect(
        Rect::new(0.0, 0.0, state.width, state.height),
        &Fill::Solid(Color::rgb(24, 22, 26)),
    );
    let ink = if state.focused {
        Color::rgb(236, 232, 226)
    } else {
        Color::rgb(140, 136, 132)
    };
    for button in ChromeButton::ALL {
        let r = state.button_rect(button);
        let lit = state.hover == Some(button) || state.pressed == Some(button);
        if lit {
            let back = match button {
                ChromeButton::Close => Color::rgb(196, 43, 28),
                _ => Color::rgb(58, 54, 60),
            };
            c.fill_rect(r, &Fill::Solid(back));
        }
        let centre = Point::new(r.x + r.w / 2.0, r.y + r.h / 2.0);
        let size = (state.height * 0.3).clamp(8.0, 12.0);
        glyph(
            &mut c,
            button,
            state.maximized,
            centre,
            size,
            &StrokeStyle::new(1.0, ink),
        );
    }
    c
}

/// Which edge or corner of a `width`×`height` window the point `(x, y)` is on, within `band` pixels of it (corners
/// take twice the band along each side), or None inside.
pub(crate) fn edge_at(
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    band: f64,
) -> Option<ResizeDirection> {
    if x < 0.0 || y < 0.0 || x >= width || y >= height {
        return None;
    }
    let corner = band * 2.0;
    let (left, right) = (x < band, x >= width - band);
    let (top, bottom) = (y < band, y >= height - band);
    let (near_left, near_right) = (x < corner, x >= width - corner);
    let (near_top, near_bottom) = (y < corner, y >= height - corner);
    use ResizeDirection::*;
    Some(match () {
        _ if (top && near_left) || (left && near_top) => NorthWest,
        _ if (top && near_right) || (right && near_top) => NorthEast,
        _ if (bottom && near_left) || (left && near_bottom) => SouthWest,
        _ if (bottom && near_right) || (right && near_bottom) => SouthEast,
        _ if top => North,
        _ if bottom => South,
        _ if left => West,
        _ if right => East,
        _ => return None,
    })
}

/// The system's pointer for resizing toward `direction`.
pub(crate) fn resize_icon(direction: ResizeDirection) -> CursorIcon {
    use ResizeDirection::*;
    match direction {
        North | South => CursorIcon::NsResize,
        East | West => CursorIcon::EwResize,
        NorthWest | SouthEast => CursorIcon::NwseResize,
        NorthEast | SouthWest => CursorIcon::NeswResize,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(width: f32) -> ChromeState {
        ChromeState {
            width,
            height: 34.0,
            pixel_width: width as u32,
            pixel_height: 34,
            button_width: 46.0,
            hover: None,
            pressed: None,
            maximized: false,
            focused: true,
        }
    }

    #[test]
    fn the_buttons_stand_at_the_right_end_close_last() {
        let s = state(1000.0);
        assert_eq!(s.button_rect(ChromeButton::Close).x, 954.0);
        assert_eq!(s.button_rect(ChromeButton::Maximize).x, 908.0);
        assert_eq!(s.button_rect(ChromeButton::Minimize).x, 862.0);
        assert_eq!(s.button_at(999.0), Some(ChromeButton::Close));
        assert_eq!(s.button_at(930.0), Some(ChromeButton::Maximize));
        assert_eq!(s.button_at(862.0), Some(ChromeButton::Minimize));
        assert_eq!(s.button_at(861.9), None);
        assert_eq!(s.button_at(10.0), None);
    }

    #[test]
    fn edges_and_corners_resize_and_the_inside_does_not() {
        let edge = |x, y| edge_at(x, y, 800.0, 600.0, 6.0);
        assert_eq!(edge(400.0, 300.0), None);
        assert_eq!(edge(2.0, 300.0), Some(ResizeDirection::West));
        assert_eq!(edge(798.0, 300.0), Some(ResizeDirection::East));
        assert_eq!(edge(400.0, 1.0), Some(ResizeDirection::North));
        assert_eq!(edge(400.0, 599.0), Some(ResizeDirection::South));
        assert_eq!(edge(1.0, 1.0), Some(ResizeDirection::NorthWest));
        assert_eq!(edge(10.0, 2.0), Some(ResizeDirection::NorthWest));
        assert_eq!(edge(797.0, 590.0), Some(ResizeDirection::SouthEast));
        assert_eq!(edge(-1.0, 300.0), None);
    }

    #[test]
    fn the_plain_strip_is_painted_at_the_window_pixels() {
        let mut s = state(640.0);
        s.pixel_width = 960;
        s.pixel_height = 51;
        s.hover = Some(ChromeButton::Close);
        let c = paint_default(&s);
        assert_eq!((c.pixel_width(), c.pixel_height()), (960, 51));
        // the close button lit red under the pointer, the rest dark
        let px = c.pixel(950, 4).unwrap();
        assert!(px[0] > 150 && px[1] < 80, "{px:?}");
        let px = c.pixel(20, 20).unwrap();
        assert!(px[0] < 40, "{px:?}");
    }
}
