//! Painting only what changed since the last frame.
//!
//! A window that is painted again after a hover or a click has changed in a few
//! boxes, and painting all of it again costs the whole window. [`Repainter`]
//! keeps the last frame and a note of what each box looked like; the next frame
//! compares the boxes with the notes, takes the room the changed ones can have
//! inked (before and after) as the part to paint again, and paints that part
//! alone over the kept pixels. Whatever it cannot be sure of (a new size, a new
//! scale, a part that is most of the window) it paints whole, so the result is
//! always the pixels a whole paint gives.

use florui_style::StyleMap;
use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

use florui_layout::BoxLayout;
use florui_style::{BackgroundImage, ComputedStyle, NodeId, Rgba, Tree};
use florui_text::Font;

use super::material::Params;
use super::{
    Canvas, ImagePaint, Surface, TextInputPaint, absolute_position, image_source,
    node_filter_inflation, own_extent, paint_nodes, resolve_projection, subtree_extent,
    to_tiny_skia_color,
};

/// A rectangle `(x0, y0, x1, y1)` in painted pixels.
type Area = (f32, f32, f32, f32);

/// Everything one frame is painted from.
pub struct PaintInputs<'a> {
    pub font: &'a mut Font,
    pub width: u32,
    pub height: u32,
    pub canvas_color: Rgba,
    pub arena: &'a Tree,
    pub styles: &'a StyleMap,
    /// In painted pixels.
    pub layouts: &'a HashMap<NodeId, BoxLayout>,
    pub scale_factor: f32,
    pub text_inputs: Option<&'a HashMap<NodeId, TextInputPaint>>,
    pub images: Option<&'a HashMap<NodeId, ImagePaint>>,
    /// Whether a frame painted whole may be painted in bands on the thread pool.
    pub parallel: bool,
}

/// What painting the last frame left, and how the next one was painted.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Repaint {
    /// The whole frame was painted.
    Whole,
    /// Nothing had changed, so the frame is the one before it.
    Nothing,
    /// Only some parts were painted again: `rects` rectangles of the frame,
    /// `pixels` painted pixels in all, within `bounds` (`x0, y0, x1, y1`).
    Part {
        rects: usize,
        pixels: u64,
        bounds: (i32, i32, i32, i32),
    },
}

/// What a box looked like when it was last painted, so a change shows.
struct Note {
    style: Option<ComputedStyle>,
    layout: Option<BoxLayout>,
    /// What the tree says about the box: its tag, classes, attributes, text,
    /// parent and children.
    shape: u64,
    /// The room the box can ink, with the boxes it moves or filters.
    ink: Area,
    /// Painted from state this module cannot see change (an editable field's
    /// caret and selection), so painted again whenever any frame is.
    always: bool,
    /// Which decoded image it paints, as an address.
    image: usize,
    /// Which versions of the pictures its style names are here. A `url()` picture is loaded
    /// apart from the style, and can arrive or be replaced while every other field stays the
    /// same, which left the frame without it.
    pictures: u64,
    /// The reach of its backdrop filter or glass and the box it filters, `None`
    /// without one.
    backdrop: Option<(f32, Area)>,
}

struct Memo {
    canvas: Canvas,
    width: u32,
    height: u32,
    canvas_color: Rgba,
    scale_factor: f32,
    notes: HashMap<NodeId, Note>,
}

/// Paints frames, keeping the last to paint only what changed in the next.
#[derive(Default)]
pub struct Repainter {
    memo: Option<Memo>,
    last: Option<Repaint>,
    /// The rectangles `(x0, y0, x1, y1)` the last frame painted again, when it
    /// was painted over the one before.
    parts: Option<Vec<(i32, i32, i32, i32)>>,
}

/// More of the window than this is painted whole: bookkeeping for a part that
/// large costs more than it saves.
const MOST_OF_THE_WINDOW: f32 = 0.6;

/// Room around a changed box that its anti-aliased edge can reach.
const FRINGE: f32 = 2.0;

/// Pixels painted beyond the part and thrown away.
const EDGE_ROOM: i32 = 16;

impl Repainter {
    pub fn new() -> Self {
        Self::default()
    }

    /// How the last frame was painted.
    pub fn last(&self) -> Option<Repaint> {
        self.last
    }

    /// What the last frame changed of the one before it, as rectangles in painted
    /// pixels: empty when nothing changed, `None` when it was painted whole and
    /// so may differ everywhere.
    pub fn last_parts(&self) -> Option<&[(i32, i32, i32, i32)]> {
        self.parts.as_deref()
    }

    /// The bytes the last frame and the records of its boxes take: the frame is
    /// counted whole, a record by its own size alone (not the styles and text it
    /// points to), so the second figure is a floor.
    pub fn held_bytes(&self) -> (usize, usize) {
        self.memo.as_ref().map_or((0, 0), |memo| {
            (
                memo.canvas.data().len(),
                memo.notes.len() * std::mem::size_of::<Note>(),
            )
        })
    }

    /// Forgets the last frame: the next one is painted whole.
    pub fn forget(&mut self) {
        self.memo = None;
    }

    /// Paints the frame `inputs` describe and returns it.
    pub fn paint(&mut self, inputs: PaintInputs<'_>) -> &Canvas {
        self.repaint(inputs);
        self.canvas()
    }

    /// The frame last painted.
    ///
    /// # Panics
    ///
    /// Panics before any frame has been painted.
    pub fn canvas(&self) -> &Canvas {
        &self
            .memo
            .as_ref()
            .expect("a frame was painted before it is asked for")
            .canvas
    }

    /// [`Self::paint`] without handing the frame back, so that what it changed
    /// can be asked for before the frame is read.
    pub fn repaint(&mut self, inputs: PaintInputs<'_>) {
        let PaintInputs {
            font,
            width,
            height,
            canvas_color,
            arena,
            styles,
            layouts,
            scale_factor,
            text_inputs,
            images,
            parallel,
        } = inputs;
        let (kept_canvas, kept_notes) = match self.memo.take() {
            Some(memo)
                if memo.width == width
                    && memo.height == height
                    && memo.canvas_color == canvas_color
                    && memo.scale_factor == scale_factor =>
            {
                (Some(memo.canvas), Some(memo.notes))
            }
            _ => (None, None),
        };

        let fresh = take_notes(
            (width, height),
            font,
            arena,
            styles,
            layouts,
            scale_factor,
            text_inputs,
            images,
        );
        let part = kept_notes
            .as_ref()
            .and_then(|old| damage(old, &fresh, (width, height)));

        let mut changed: Option<Vec<(i32, i32, i32, i32)>> = None;
        let (canvas, repaint) = match (kept_canvas, kept_notes, part) {
            (Some(canvas), Some(_), Some(Damage::Nothing)) => {
                changed = Some(Vec::new());
                (canvas, Repaint::Nothing)
            }
            (Some(mut canvas), Some(_), Some(Damage::Parts(areas))) => {
                let mut pixels = 0u64;
                let mut bounds = (i32::MAX, i32::MAX, i32::MIN, i32::MIN);
                let rects: Vec<(i32, i32, i32, i32)> = areas
                    .iter()
                    .map(|area| {
                        (
                            (area.0.floor() as i32).max(0),
                            (area.1.floor() as i32).max(0),
                            (area.2.ceil() as i32).min(width as i32),
                            (area.3.ceil() as i32).min(height as i32),
                        )
                    })
                    .filter(|&(x0, y0, x1, y1)| x1 > x0 && y1 > y0)
                    .collect();
                for &(x0, y0, x1, y1) in &rects {
                    repaint_part(
                        &mut canvas,
                        (x0, y0, x1, y1),
                        font,
                        canvas_color,
                        arena,
                        styles,
                        layouts,
                        scale_factor,
                        text_inputs,
                        images,
                    );
                    pixels += ((x1 - x0) as u64) * ((y1 - y0) as u64);
                    bounds = (
                        bounds.0.min(x0),
                        bounds.1.min(y0),
                        bounds.2.max(x1),
                        bounds.3.max(y1),
                    );
                }
                let count = rects.len();
                changed = Some(rects);
                (
                    canvas,
                    Repaint::Part {
                        rects: count,
                        pixels,
                        bounds,
                    },
                )
            }
            _ => (
                if parallel {
                    super::paint_to_buffer_banded(
                        font,
                        width,
                        height,
                        canvas_color,
                        arena,
                        styles,
                        layouts,
                        scale_factor,
                        text_inputs,
                        images,
                    )
                } else {
                    super::paint_to_buffer_with_desktop_extras(
                        font,
                        width,
                        height,
                        canvas_color,
                        arena,
                        styles,
                        layouts,
                        scale_factor,
                        text_inputs,
                        images,
                    )
                },
                Repaint::Whole,
            ),
        };
        self.last = Some(repaint);
        self.parts = changed;
        self.memo = Some(Memo {
            canvas,
            width,
            height,
            canvas_color,
            scale_factor,
            notes: fresh,
        });
    }
}

enum Damage {
    Nothing,
    Parts(Vec<Area>),
}

/// The parts of the frame that have to be painted again, or `None` when that is
/// too much to be worth it.
fn damage(
    old: &HashMap<NodeId, Note>,
    new: &HashMap<NodeId, Note>,
    size: (u32, u32),
) -> Option<Damage> {
    let mut parts: Vec<Area> = Vec::new();
    for (id, note) in new {
        match old.get(id) {
            Some(before) if same(before, note) && !note.always => {}
            Some(before) => {
                parts.push(before.ink);
                parts.push(note.ink);
            }
            None => parts.push(note.ink),
        }
    }
    for (id, before) in old {
        if !new.contains_key(id) {
            parts.push(before.ink);
        }
    }
    if parts.is_empty() {
        return Some(Damage::Nothing);
    }
    // A backdrop filter or glass reads the pixels around the box it filters, so a
    // change within its reach changes it, and what it filters has to be there to
    // be filtered: the whole box is painted again.
    loop {
        let before = parts.len();
        for note in new.values() {
            let Some((reach, area)) = note.backdrop else {
                continue;
            };
            let touched = parts.iter().any(|&part| {
                overlaps(
                    (
                        part.0 - reach,
                        part.1 - reach,
                        part.2 + reach,
                        part.3 + reach,
                    ),
                    area,
                )
            });
            if touched && !parts.iter().any(|&part| contains(part, area)) {
                parts.push(area);
            }
        }
        if parts.len() == before {
            break;
        }
    }
    let frame = (0.0, 0.0, size.0 as f32, size.1 as f32);
    let mut parts: Vec<Area> = parts
        .into_iter()
        .map(|part| {
            (
                (part.0 - FRINGE).max(frame.0),
                (part.1 - FRINGE).max(frame.1),
                (part.2 + FRINGE).min(frame.2),
                (part.3 + FRINGE).min(frame.3),
            )
        })
        .filter(|part| part.2 > part.0 && part.3 > part.1)
        .collect();
    if parts.is_empty() {
        return Some(Damage::Nothing);
    }
    merge(&mut parts);
    let pixels: f32 = parts.iter().map(|p| (p.2 - p.0) * (p.3 - p.1)).sum();
    if pixels > MOST_OF_THE_WINDOW * size.0 as f32 * size.1 as f32 {
        return None;
    }
    Some(Damage::Parts(parts))
}

/// Joins parts that touch, or whose joint rectangle is hardly larger than they
/// are together, until none is left to join.
fn merge(parts: &mut Vec<Area>) {
    let area = |p: Area| (p.2 - p.0) * (p.3 - p.1);
    'again: loop {
        for i in 0..parts.len() {
            for j in i + 1..parts.len() {
                let (a, b) = (parts[i], parts[j]);
                let joined = union(a, b);
                if overlaps(a, b) || area(joined) <= JOIN_WASTE * (area(a) + area(b)) {
                    parts[i] = joined;
                    parts.swap_remove(j);
                    continue 'again;
                }
            }
        }
        break;
    }
}

/// How much larger than two parts together the rectangle holding both may be
/// for them to be painted as one.
const JOIN_WASTE: f32 = 1.25;

fn same(a: &Note, b: &Note) -> bool {
    a.shape == b.shape
        && a.layout == b.layout
        && a.image == b.image
        && a.pictures == b.pictures
        // Also what layout found outside the box, such as the room of a list marker.
        && a.ink == b.ink
        && a.style == b.style
        && a.backdrop == b.backdrop
}

fn union(a: Area, b: Area) -> Area {
    (a.0.min(b.0), a.1.min(b.1), a.2.max(b.2), a.3.max(b.3))
}

fn overlaps(a: Area, b: Area) -> bool {
    a.0 < b.2 && b.0 < a.2 && a.1 < b.3 && b.1 < a.3
}

fn contains(outer: Area, inner: Area) -> bool {
    outer.0 <= inner.0 && outer.1 <= inner.1 && outer.2 >= inner.2 && outer.3 >= inner.3
}

/// The versions of the pictures `style` draws, as one number: 0 while none of them has
/// ever changed, as is so of a `data:` picture or an unchanged file.
fn pictures_of(style: &ComputedStyle) -> u64 {
    let layers = style.background_layers.iter().map(|layer| &layer.image);
    let masks = style.mask.iter().map(|mask| &mask.layer.image);
    let border = style.border_image.as_deref().map(|border| &border.source);
    let mask_box = style
        .mask_box_image
        .as_deref()
        .and_then(florui_style::resolve_mask_box_image);
    let mask_box = mask_box.as_deref().map(|border| &border.source);
    let images = layers
        .chain(masks)
        .chain(border)
        .chain(mask_box)
        .chain(style.list_style_image.as_ref());

    let mut hasher = DefaultHasher::new();
    let mut changed = false;
    for (index, image) in images.enumerate() {
        if let BackgroundImage::Url(url) = image {
            let revision = image_source::revision(url);
            if revision != 0 {
                (index, revision).hash(&mut hasher);
                changed = true;
            }
        }
    }
    let first_line = style.first_line.as_deref().map_or(0, pictures_of);
    if first_line != 0 {
        first_line.hash(&mut hasher);
        changed = true;
    }
    if changed { hasher.finish() } else { 0 }
}

/// Writes a note for every box of the tree.
#[allow(clippy::too_many_arguments)]
fn take_notes(
    (width, height): (u32, u32),
    font: &mut Font,
    arena: &Tree,
    styles: &StyleMap,
    layouts: &HashMap<NodeId, BoxLayout>,
    scale_factor: f32,
    text_inputs: Option<&HashMap<NodeId, TextInputPaint>>,
    images: Option<&HashMap<NodeId, ImagePaint>>,
) -> HashMap<NodeId, Note> {
    let ids = arena.find_all(|_, _| true);
    let inks = node_inks(font, arena, styles, layouts, scale_factor);
    let mut notes = HashMap::with_capacity(ids.len());
    for &id in &ids {
        let style = styles.get(&id);
        let layout = layouts.get(&id).copied();
        let (x, y) = absolute_position(arena, layouts, id);
        let ink = inks.get(&id).copied().unwrap_or((x, y, x, y));
        // Only for boxes in the frame: asking counts as using a downloaded picture, and one of
        // a box scrolled far away must stay free to be let go.
        let on_screen = overlaps(ink, (0.0, 0.0, width as f32, height as f32));
        let pictures = style.filter(|_| on_screen).map_or(0, pictures_of);
        let backdrop = style.zip(layout).and_then(|(s, layout)| {
            // A blur reads only the box it filters; glass can read a little beyond it.
            let moved = match &s.glass {
                florui_style::GlassSpec::Material(material) => {
                    Params::resolve(material, scale_factor).map_or(0.0, |p| p.reach() as f32)
                }
                _ => 0.0,
            };
            let filters = !s.backdrop_filter.is_empty() || moved > 0.0;
            filters.then_some((moved, (x, y, x + layout.width, y + layout.height)))
        });
        notes.insert(
            id,
            Note {
                style: style.cloned(),
                layout,
                shape: shape_of(arena, id),
                ink,
                always: text_inputs.is_some_and(|inputs| inputs.contains_key(&id)),
                image: images
                    .and_then(|images| images.get(&id))
                    .map_or(0, |image| std::sync::Arc::as_ptr(image) as usize),
                pictures,
                backdrop,
            },
        );
    }
    notes
}

/// What `top` and everything under it paint, once it is moved or filtered.
fn group_extent(
    font: &mut Font,
    arena: &Tree,
    styles: &StyleMap,
    layouts: &HashMap<NodeId, BoxLayout>,
    top: NodeId,
    scale_factor: f32,
) -> Area {
    let (x, y) = absolute_position(arena, layouts, top);
    if styles.get(&top).is_some_and(florui_layout::preserves_3d) {
        return super::scene3d::scene_extent(arena, styles, layouts, font, top, scale_factor)
            .unwrap_or((x, y, x, y));
    }
    let Some((x0, y0, x1, y1)) =
        subtree_extent(arena, styles, layouts, font, top, x, y, scale_factor)
    else {
        return (x, y, x, y);
    };
    if styles.get(&top).is_none() {
        return (x0, y0, x1, y1);
    }
    let pad = node_filter_inflation(arena, styles, layouts, top, scale_factor);
    resolve_projection(arena, styles, layouts, top, (x, y), scale_factor)
        .map_rect_aabb(x0 - pad, y0 - pad, x1 + pad, y1 + pad)
        .unwrap_or((x, y, x, y))
}

/// The room each box can ink, with the boxes it moves or filters: everything
/// under a box that is moved or filtered is inked where that box puts it.
pub(crate) fn node_inks(
    font: &mut Font,
    arena: &Tree,
    styles: &StyleMap,
    layouts: &HashMap<NodeId, BoxLayout>,
    scale_factor: f32,
) -> HashMap<NodeId, Area> {
    let ids = arena.find_all(|_, _| true);
    // The box that moves or filters everything below it, found from the top
    // down so a box under one is painted again with it.
    let mut top_group: HashMap<NodeId, Option<NodeId>> = HashMap::with_capacity(ids.len());
    let mut group_ink: HashMap<NodeId, Area> = HashMap::new();
    for &id in &ids {
        let above = arena
            .parent(id)
            .and_then(|parent| top_group.get(&parent).copied().flatten());
        let own = styles
            .get(&id)
            .is_some_and(|s| s.has_transform() || s.preserve_3d || s.has_group_effect())
            || crate::blend::isolates(arena, styles, id);
        top_group.insert(id, above.or(own.then_some(id)));
    }
    let mut inks = HashMap::with_capacity(ids.len());
    for &id in &ids {
        let (x, y) = absolute_position(arena, layouts, id);
        let ink = match top_group.get(&id).copied().flatten() {
            Some(top) => *group_ink
                .entry(top)
                .or_insert_with(|| group_extent(font, arena, styles, layouts, top, scale_factor)),
            None => own_extent(arena, styles, layouts, font, id, x, y, scale_factor)
                .unwrap_or((x, y, x, y)),
        };
        inks.insert(id, ink);
    }
    inks
}

/// What the tree says about `id`, as a number.
fn shape_of(arena: &Tree, id: NodeId) -> u64 {
    let mut hasher = DefaultHasher::new();
    arena.tag(id).hash(&mut hasher);
    arena.classes(id).hash(&mut hasher);
    arena.attrs(id).hash(&mut hasher);
    arena.text_content(id).hash(&mut hasher);
    for item in arena.inline_items(id) {
        match item {
            florui_style::InlineItem::Text(text) => text.hash(&mut hasher),
            florui_style::InlineItem::Element(node) => node.hash(&mut hasher),
        }
    }
    arena.parent(id).hash(&mut hasher);
    arena.children(id).hash(&mut hasher);
    hasher.finish()
}

/// Paints `area` of `canvas` again, on a surface of its own that is just that
/// part: cleared to the canvas color, then every box that reaches into it, in
/// paint order. What lies outside the surface is cut by its edge, with no mask
/// to round a pixel differently from the way the whole frame has it.
#[allow(clippy::too_many_arguments)]
fn repaint_part(
    canvas: &mut Canvas,
    (x0, y0, x1, y1): (i32, i32, i32, i32),
    font: &mut Font,
    canvas_color: Rgba,
    arena: &Tree,
    styles: &StyleMap,
    layouts: &HashMap<NodeId, BoxLayout>,
    scale_factor: f32,
    text_inputs: Option<&HashMap<NodeId, TextInputPaint>>,
    images: Option<&HashMap<NodeId, ImagePaint>>,
) {
    // The part is painted with room all round it, and only the part is kept:
    // a shape cut by the edge of a surface comes out a little different within
    // a few pixels of that edge.
    let (canvas_width, canvas_height) = (canvas.width() as i32, canvas.height() as i32);
    let (px0, py0) = ((x0 - EDGE_ROOM).max(0), (y0 - EDGE_ROOM).max(0));
    let (px1, py1) = (
        (x1 + EDGE_ROOM).min(canvas_width),
        (y1 + EDGE_ROOM).min(canvas_height),
    );
    let Some(mut part) = Surface::new((px1 - px0) as u32, (py1 - py0) as u32, (px0, py0)) else {
        return;
    };
    part.pixmap.fill(to_tiny_skia_color(canvas_color));
    paint_nodes(
        &mut part,
        arena,
        styles,
        layouts,
        font,
        None,
        arena.roots(),
        scale_factor,
        None,
        text_inputs,
        images,
    );
    let part_width = (px1 - px0) as usize;
    let from = part.pixmap.data();
    let row = (x1 - x0) as usize * 4;
    let target = canvas.data_mut();
    for line in y0..y1 {
        let at = (((line - py0) as usize) * part_width + (x0 - px0) as usize) * 4;
        let to = (line as usize * canvas_width as usize + x0 as usize) * 4;
        target[to..to + row].copy_from_slice(&from[at..at + row]);
    }
}

#[cfg(test)]
mod tests {
    use florui::prelude::*;
    use florui_style::{Arena, InteractionState};
    use taffy::prelude::{Size, TaffyMaxContent};

    use super::*;

    /// The frame is much larger than the box, so a change to the box is painted as
    /// a part and not as a whole frame.
    const FRAME: u32 = 100;

    fn div(class: &str, children: Vec<Element>) -> Element {
        Element::node("div", vec![("class".into(), class.into())], children)
    }

    struct Page {
        font: Font,
        arena: Arena,
        styles: StyleMap,
        layouts: HashMap<NodeId, BoxLayout>,
    }

    impl Page {
        fn new(css: &str) -> Self {
            Self::of(&div("box", Vec::new()), css)
        }

        fn of(tree: &Element, css: &str) -> Self {
            let arena = Arena::build(tree);
            let rules = florui_style::parse_stylesheet(css).expect("a stylesheet");
            let styles = florui_style::compute(
                &arena,
                &rules,
                &InteractionState::new(),
                florui_style::Viewport::default(),
                &mut florui_style::AnimationTimeline::default(),
            );
            let mut font = Font::load_embedded();
            let layouts =
                florui_layout::compute_layout(&mut font, &arena, &styles, Size::MAX_CONTENT)
                    .expect("a layout");
            Self {
                font,
                arena,
                styles,
                layouts,
            }
        }

        fn lay_out(&mut self) {
            self.layouts = florui_layout::compute_layout(
                &mut self.font,
                &self.arena,
                &self.styles,
                Size::MAX_CONTENT,
            )
            .expect("a layout");
        }

        fn repaint(&mut self, repainter: &mut Repainter) {
            repainter.repaint(PaintInputs {
                font: &mut self.font,
                width: FRAME,
                height: FRAME,
                canvas_color: Rgba::opaque(255, 255, 255),
                arena: &self.arena,
                styles: &self.styles,
                layouts: &self.layouts,
                scale_factor: 1.0,
                text_inputs: None,
                images: None,
                parallel: false,
            });
        }

        fn painted_whole(&mut self) -> Canvas {
            let mut fresh = Repainter::new();
            self.repaint(&mut fresh);
            fresh.canvas().clone()
        }
    }

    fn red_png() -> Vec<u8> {
        png_of(4)
    }

    /// A red square picture of the given side.
    fn png_of(side: u32) -> Vec<u8> {
        let mut bytes = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut bytes, side, side);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header().expect("a header");
            writer
                .write_image_data(&[255, 0, 0, 255].repeat((side * side) as usize))
                .expect("pixels");
        }
        bytes
    }

    /// A path for one test's picture, with no file at it yet.
    fn picture_path(name: &str) -> (std::path::PathBuf, String) {
        let path = std::env::temp_dir().join(format!("florui-{name}-{}.png", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let mut url = path.to_string_lossy().replace('\\', "/");
        // A stylesheet reads a drive letter as the scheme of a URL, which it writes in
        // lower case. A test has to load under the text the box holds: under another
        // one it loads a picture of its own, and the box's is never seen to arrive.
        if url.as_bytes().get(1) == Some(&b':') {
            url[..1].make_ascii_lowercase();
        }
        (path, url)
    }

    #[test]
    fn a_picture_that_arrives_after_the_first_paint_is_painted() {
        // A name each: a picture another round has loaded would not be one that arrives.
        for (name, property) in [
            ("late-background", "background-image: url(\"URL\");"),
            (
                "late-border",
                "border: 6px solid black; border-image: url(\"URL\") 1;",
            ),
            (
                "late-mask",
                "background-color: black; mask-image: url(\"URL\");",
            ),
            (
                "late-mask-box",
                "background-color: black; -webkit-mask-box-image: url(\"URL\") 1 / 4px;",
            ),
        ] {
            let (path, url) = picture_path(name);
            let mut page = Page::new(&format!(
                ".box {{ width: 20px; height: 20px; {} }}",
                property.replace("URL", &url)
            ));
            let mut repainter = Repainter::new();
            page.repaint(&mut repainter);
            let without = repainter.canvas().clone();

            std::fs::write(&path, red_png()).expect("a file");
            // What a loader does when the picture it was asked for is there.
            assert!(florui_assets::url_image::load(&url).is_some());
            page.repaint(&mut repainter);

            let whole = page.painted_whole();
            assert!(
                without.data() != whole.data(),
                "the picture shows: {property}"
            );
            assert!(
                repainter.canvas().data() == whole.data(),
                "the frame painted over the last one lacks the picture: {property}, {:?}",
                repainter.last()
            );
            page.repaint(&mut repainter);
            assert_eq!(repainter.last(), Some(Repaint::Nothing), "{property}");
            let _ = std::fs::remove_file(&path);
        }
    }

    /// The marker is outside the item's box, further than any text of it could reach.
    #[test]
    fn a_marker_picture_that_arrives_after_the_first_paint_is_painted() {
        late_marker("late-marker", 32);
    }

    /// A picture smaller than the bullet drawn until it arrives: the bullet has to go.
    #[test]
    fn a_small_marker_picture_replaces_the_bullet_drawn_before_it() {
        late_marker("late-small-marker", 4);
    }

    fn late_marker(name: &str, side: u32) {
        let (path, url) = picture_path(name);
        let mut page = marker_page(&url);
        let mut repainter = Repainter::new();
        page.repaint(&mut repainter);
        let without = repainter.canvas().clone();

        std::fs::write(&path, png_of(side)).expect("a file");
        assert!(florui_assets::url_image::load(&url).is_some());
        // The room of the marker follows the picture's size, so the page is laid out again.
        page.lay_out();
        page.repaint(&mut repainter);

        let whole = page.painted_whole();
        assert!(without.data() != whole.data(), "the picture shows");
        assert!(
            repainter.canvas().data() == whole.data(),
            "the frame painted over the last one lacks the marker: {:?}",
            repainter.last()
        );
        let _ = std::fs::remove_file(&path);
    }

    /// Every frame asks where each box paints, a frame with nothing to paint too. That
    /// must not read a picture: one removed meanwhile would be found to be gone.
    #[test]
    fn a_frame_with_nothing_to_paint_does_not_read_the_marker_picture_again() {
        let (path, url) = picture_path("kept-marker");
        std::fs::write(&path, png_of(32)).expect("a file");
        let mut page = marker_page(&url);
        let mut repainter = Repainter::new();
        page.repaint(&mut repainter);
        let read = florui_assets::url_image::revision(&url);
        std::fs::remove_file(&path).expect("removed");

        page.repaint(&mut repainter);
        assert_eq!(florui_assets::url_image::revision(&url), read);
        assert_eq!(repainter.last(), Some(Repaint::Nothing));
    }

    /// A part painted where only the marker is, and nothing of its item's box.
    #[test]
    fn painting_the_room_of_a_marker_alone_keeps_the_marker() {
        let (path, url) = picture_path("part-marker");
        std::fs::write(&path, png_of(32)).expect("a file");
        let mut page = marker_page(&url);
        let whole = page.painted_whole();
        let mut part = whole.clone();
        repaint_part(
            &mut part,
            (12, 30, 24, 50),
            &mut page.font,
            Rgba::opaque(255, 255, 255),
            &page.arena,
            &page.styles,
            &page.layouts,
            1.0,
            None,
            None,
        );
        assert!(part.data() == whole.data(), "the marker was painted over");
        let _ = std::fs::remove_file(&path);
    }

    /// A list item far enough into the frame for its marker to be in it, with no text
    /// of its own, whose room for glyphs would widen its ink.
    fn marker_page(url: &str) -> Page {
        // The room left of the item is its parent's: a margin on a root moves nothing.
        let css = format!(
            ".outer {{ padding: 40px 0 0 50px; }} \
             .box {{ display: list-item; width: 20px; height: 20px; \
             list-style-image: url(\"{url}\"); }} .inner {{ height: 20px; }}"
        );
        Page::of(
            &div("outer", vec![div("box", vec![div("inner", Vec::new())])]),
            &css,
        )
    }

    #[test]
    fn a_picture_there_from_the_start_is_not_painted_again() {
        let (path, url) = picture_path("early-picture");
        std::fs::write(&path, red_png()).expect("a file");
        let mut page = Page::new(&format!(
            ".box {{ width: 20px; height: 20px; background-image: url(\"{url}\"); }}"
        ));
        let mut repainter = Repainter::new();
        page.repaint(&mut repainter);
        page.repaint(&mut repainter);
        assert_eq!(repainter.last(), Some(Repaint::Nothing));
        let _ = std::fs::remove_file(&path);
    }

    /// What repaints or skips a box trusts the room given for its marker, which is
    /// right of the item in a right to left list and in painted pixels.
    #[test]
    fn the_room_of_a_marker_holds_it_right_to_left_on_a_dense_screen() {
        const SCALE: f32 = 2.0;
        let (path, url) = picture_path("rtl-marker");
        std::fs::write(&path, png_of(8)).expect("a file");
        for marker in [
            "list-style-type: square".to_owned(),
            "list-style-type: decimal".to_owned(),
            format!("list-style-image: url(\"{url}\")"),
        ] {
            let css = format!(
                ".outer {{ direction: rtl; padding: 10px 30px 0 0; width: 40px; }} \
                 .box {{ display: list-item; width: 20px; height: 20px; {marker}; }}"
            );
            let mut page = Page::of(&div("outer", vec![div("box", Vec::new())]), &css);
            // As a window on a dense screen does: the boxes are scaled, not the margins.
            for layout in page.layouts.values_mut() {
                layout.x *= SCALE;
                layout.y *= SCALE;
                layout.width *= SCALE;
                layout.height *= SCALE;
            }
            let mut repainter = Repainter::new();
            repainter.repaint(PaintInputs {
                font: &mut page.font,
                width: FRAME * 2,
                height: FRAME,
                canvas_color: Rgba::opaque(255, 255, 255),
                arena: &page.arena,
                styles: &page.styles,
                layouts: &page.layouts,
                scale_factor: SCALE,
                text_inputs: None,
                images: None,
                parallel: false,
            });
            let item = page.arena.children(page.arena.roots()[0])[0];
            let (x, y) = crate::absolute_position(&page.arena, &page.layouts, item);
            let (left, top, right, bottom) = florui_layout::outside_marker_extent(
                &page.styles,
                &page.layouts,
                item,
                (x, y),
                SCALE,
            )
            .expect("an outside marker");

            // Nothing else paints on this page.
            let mut painted = 0;
            for (index, pixel) in repainter.canvas().data().chunks(4).enumerate() {
                if pixel == [255, 255, 255, 255] {
                    continue;
                }
                painted += 1;
                let index = u32::try_from(index).expect("a small frame");
                let at_x = (index % (FRAME * 2)) as f32 + 0.5;
                let at_y = (index / (FRAME * 2)) as f32 + 0.5;
                assert!(
                    at_x >= x + page.layouts[&item].width,
                    "{marker}: the marker is right of its item, not at {at_x}"
                );
                assert!(
                    at_x > left && at_x < right && at_y > top && at_y < bottom,
                    "{marker}: ({at_x}, {at_y}) is outside ({left}, {top}, {right}, {bottom})"
                );
            }
            assert!(painted > 0, "{marker}: the marker shows");
        }
        let _ = std::fs::remove_file(&path);
    }
}
