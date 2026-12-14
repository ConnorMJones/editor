use std::sync::Arc;

use gpui::{App, RenderImage, Window};

pub struct Trimmed {
    pub kept: usize,
    pub dropped: usize,
}

pub struct Held<K> {
    pub key: K,
    pub age: u64,
    pub bytes: usize,
}

pub trait Images {
    type Key;

    fn held(&self) -> impl Iterator<Item = Held<Self::Key>>;
    fn remove(&mut self, key: &Self::Key) -> Option<Arc<RenderImage>>;
}

pub fn bytes(image: &RenderImage) -> usize {
    let size = image.size(0);
    size.width.0 as usize * size.height.0 as usize * 4
}

pub fn keep_within(
    images: &mut impl Images,
    budget: usize,
    window: &mut Window,
    cx: &mut App,
) -> Trimmed {
    let mut kept: usize = images.held().map(|held| held.bytes).sum();
    let mut dropped = 0;
    match kept.checked_sub(budget) {
        Some(1..) => {}
        Some(0) | None => return Trimmed { kept, dropped },
    }
    let mut held: Vec<Held<_>> = images.held().filter(|held| held.age > 0).collect();
    held.sort_by_key(|held| std::cmp::Reverse(held.age));
    for held in held {
        match kept.checked_sub(budget) {
            Some(1..) => {}
            Some(0) | None => break,
        }
        match images.remove(&held.key) {
            Some(image) => cx.drop_image(image, Some(window)),
            None => {}
        }
        kept -= held.bytes;
        dropped += 1;
    }
    Trimmed { kept, dropped }
}
