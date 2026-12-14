use std::num::NonZeroU32;

use model::geom::{Point, Rect, Surface, Vector};

use crate::{Area, Side};

// How far an edge leaves its card before it bends toward the other.
pub const BEND: f32 = 80.0;
pub const SIDES: [Side; 4] = [Side::Top, Side::Right, Side::Bottom, Side::Left];

impl Area {
    pub fn new(x: i64, y: i64, width: i64, height: i64) -> Option<Area> {
        let side = |length: i64| u32::try_from(length).ok().and_then(NonZeroU32::new);
        Some(Area {
            x,
            y,
            width: side(width)?,
            height: side(height)?,
        })
    }

    pub fn surface(self) -> Rect<Surface> {
        Rect::spanning(
            Point::new(self.x as f32, self.y as f32),
            Point::new(self.right() as f32, self.bottom() as f32),
        )
    }

    pub fn centre(self) -> Point<Surface> {
        let bounds = self.surface();
        let (min, max) = (bounds.min(), bounds.max());
        Point::new((min.x + max.x) / 2.0, (min.y + max.y) / 2.0)
    }

    pub fn facing(self, to: Area) -> Side {
        let (a, b) = (self.centre(), to.centre());
        let (dx, dy) = (b.x - a.x, b.y - a.y);
        use std::cmp::Ordering::{Equal, Greater, Less};
        match (
            dx.abs().total_cmp(&dy.abs()),
            dx.total_cmp(&0.0),
            dy.total_cmp(&0.0),
        ) {
            (Greater | Equal, Greater | Equal, _) => Side::Right,
            (Greater | Equal, Less, _) => Side::Left,
            (Less, _, Greater | Equal) => Side::Bottom,
            (Less, _, Less) => Side::Top,
        }
    }

    // The middle of `side`, and the way out of the card there.
    pub fn anchor(self, side: Side) -> (Point<Surface>, Vector<Surface>) {
        let bounds = self.surface();
        let (min, max) = (bounds.min(), bounds.max());
        let middle = self.centre();
        match side {
            Side::Top => (Point::new(middle.x, min.y), Vector::new(0.0, -1.0)),
            Side::Right => (Point::new(max.x, middle.y), Vector::new(1.0, 0.0)),
            Side::Bottom => (Point::new(middle.x, max.y), Vector::new(0.0, 1.0)),
            Side::Left => (Point::new(min.x, middle.y), Vector::new(-1.0, 0.0)),
        }
    }

    pub fn nearest_side(self, at: Point<Surface>) -> Side {
        (SIDES.into_iter())
            .min_by(|a, b| {
                let distance = |side: &Side| self.anchor(*side).0.distance(at);
                distance(a).total_cmp(&distance(b))
            })
            .unwrap_or(Side::Top)
    }
}

// The cubic an edge draws from `from` to `to`, leaving each card at its side or the one facing the other.
pub fn curve(
    from: Area,
    from_side: Option<Side>,
    to: Area,
    to_side: Option<Side>,
) -> [Point<Surface>; 4] {
    let (start, out) = from.anchor(from_side.unwrap_or_else(|| from.facing(to)));
    let (end, into) = to.anchor(to_side.unwrap_or_else(|| to.facing(from)));
    let bend = (start.distance(end) * 0.4).clamp(BEND * 0.5, BEND * 3.0);
    [
        start,
        start + Vector::new(out.x * bend, out.y * bend),
        end + Vector::new(into.x * bend, into.y * bend),
        end,
    ]
}

pub fn along([a, b, c, d]: [Point<Surface>; 4], t: f32) -> Point<Surface> {
    let s = 1.0 - t;
    let (wa, wb, wc, wd) = (s * s * s, 3.0 * s * s * t, 3.0 * s * t * t, t * t * t);
    Point::new(
        wa * a.x + wb * b.x + wc * c.x + wd * d.x,
        wa * a.y + wb * b.y + wc * c.y + wd * d.y,
    )
}
