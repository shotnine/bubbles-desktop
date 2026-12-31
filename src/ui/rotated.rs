//! A picture that can be turned, still or moving.

use super::*;
use gtk::subclass::prelude::*;
use gtk::{gdk, graphene};

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct Rotated {
        pub inner: RefCell<Option<gdk::Paintable>>,
        /// Quarter turns to the right.
        pub turns: Cell<u8>,
        /// Degrees more, while it is being twisted.
        pub tilt: Cell<f32>,
    }

    impl Rotated {
        fn lies(&self) -> bool {
            self.turns.get() % 2 == 1
        }
    }

    #[glib::object_subclass]
    impl ObjectSubclass for Rotated {
        const NAME: &'static str = "BubblesRotated";
        type Type = super::Rotated;
        type Interfaces = (gdk::Paintable,);
    }

    impl ObjectImpl for Rotated {}

    impl PaintableImpl for Rotated {
        fn intrinsic_width(&self) -> i32 {
            let inner = self.inner.borrow();
            inner.as_ref().map_or(0, |p| if self.lies() { p.intrinsic_height() } else { p.intrinsic_width() })
        }

        fn intrinsic_height(&self) -> i32 {
            let inner = self.inner.borrow();
            inner.as_ref().map_or(0, |p| if self.lies() { p.intrinsic_width() } else { p.intrinsic_height() })
        }

        fn intrinsic_aspect_ratio(&self) -> f64 {
            let ratio = self.inner.borrow().as_ref().map_or(0.0, |p| p.intrinsic_aspect_ratio());
            if self.lies() && ratio > 0.0 { 1.0 / ratio } else { ratio }
        }

        fn snapshot(&self, snapshot: &gdk::Snapshot, width: f64, height: f64) {
            let inner = self.inner.borrow();
            let (Some(inner), Some(to)) = (inner.as_ref(), snapshot.downcast_ref::<gtk::Snapshot>()) else { return };
            let (w, h) = if self.lies() { (height, width) } else { (width, height) };
            to.save();
            to.translate(&graphene::Point::new(width as f32 / 2.0, height as f32 / 2.0));
            // Smaller while it is at an angle, so its corners stay in view.
            let tilt = self.tilt.get();
            let (sin, cos) = f64::from(tilt).to_radians().sin_cos();
            let (sin, cos) = (sin.abs(), cos.abs());
            if tilt != 0.0 && width > 0.0 && height > 0.0 {
                let fits = (width / (width * cos + height * sin)).min(height / (width * sin + height * cos));
                to.scale(fits as f32, fits as f32);
            }
            to.rotate(f32::from(self.turns.get()) * 90.0 + tilt);
            to.translate(&graphene::Point::new(-w as f32 / 2.0, -h as f32 / 2.0));
            inner.snapshot(snapshot, w, h);
            to.restore();
        }
    }
}

glib::wrapper! {
    pub struct Rotated(ObjectSubclass<imp::Rotated>) @implements gdk::Paintable;
}

impl Rotated {
    pub(super) fn new(inner: &impl IsA<gdk::Paintable>) -> Self {
        let this: Self = glib::Object::new();
        let inner = inner.upcast_ref::<gdk::Paintable>();
        let weak = this.downgrade();
        inner.connect_invalidate_contents(move |_| {
            if let Some(this) = weak.upgrade() {
                this.invalidate_contents();
            }
        });
        let weak = this.downgrade();
        inner.connect_invalidate_size(move |_| {
            if let Some(this) = weak.upgrade() {
                this.invalidate_size();
            }
        });
        this.imp().inner.replace(Some(inner.clone()));
        this
    }

    /// A quarter turn to the right.
    pub(super) fn turn(&self) {
        self.turn_by(1);
    }

    fn turn_by(&self, quarters: i32) {
        let turns = &self.imp().turns;
        turns.set((i32::from(turns.get()) + quarters).rem_euclid(4) as u8);
        self.imp().tilt.set(0.0);
        self.invalidate_size();
        self.invalidate_contents();
    }

    /// Upright again, for another picture.
    pub(super) fn reset(&self) {
        self.turn_by(-i32::from(self.imp().turns.get()));
    }

    /// Follow two fingers that twist by so many degrees.
    fn tilt(&self, degrees: f32) {
        self.imp().tilt.set(degrees);
        self.invalidate_contents();
    }
}

/// Which way a twist of so many degrees turns the picture: a third of a
/// quarter is enough, as a hand doesn't go much further.
fn quarters(degrees: f32) -> i32 {
    ((degrees.abs() + 60.0) / 90.0).floor() as i32 * degrees.signum() as i32
}

/// Twisting two fingers on `widget` turns the picture.
pub(super) fn twist(widget: &impl IsA<gtk::Widget>, picture: &Rotated) {
    let twist = gtk::GestureRotate::new();
    let (p, last) = (picture.clone(), Rc::new(Cell::new(0.0f32)));
    let at = last.clone();
    twist.connect_angle_changed(move |_, _, by| {
        // GTK counts from 0 to a full turn; half a turn either way is meant.
        let by = by.to_degrees() as f32;
        at.set(if by > 180.0 { by - 360.0 } else { by });
        p.tilt(at.get());
    });
    let (p, at) = (picture.clone(), last.clone());
    twist.connect_end(move |_, _| p.turn_by(quarters(at.replace(0.0))));
    let p = picture.clone();
    twist.connect_cancel(move |_, _| {
        last.set(0.0);
        p.tilt(0.0);
    });
    widget.add_controller(twist);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_turned_picture_swaps_its_sides() {
        let bytes = glib::Bytes::from_owned(vec![0u8; 4 * 2 * 4]);
        let picture = gdk::MemoryTexture::new(4, 2, gdk::MemoryFormat::R8g8b8a8, &bytes, 16);
        let turned = Rotated::new(&picture);
        let size = |r: &Rotated| (r.intrinsic_width(), r.intrinsic_height(), r.intrinsic_aspect_ratio());
        assert_eq!(size(&turned), (4, 2, 2.0));
        turned.turn();
        assert_eq!(size(&turned), (2, 4, 0.5));
        turned.turn();
        assert_eq!(size(&turned), (4, 2, 2.0));
        turned.turn_by(-1);
        assert_eq!((size(&turned), turned.imp().turns.get()), ((2, 4, 0.5), 1));
        turned.reset();
        assert_eq!((size(&turned), turned.imp().turns.get()), ((4, 2, 2.0), 0));
    }

    #[test]
    fn a_twist_turns_by_quarters() {
        let seen: Vec<i32> = [0.0, 20.0, -29.0, 31.0, -31.0, 90.0, 119.0, 125.0, -170.0].into_iter().map(quarters).collect();
        assert_eq!(seen, [0, 0, 0, 1, -1, 1, 1, 2, -2]);
    }
}
