use {
    crate::*,
    crossterm::event::{MouseButton, MouseEventKind},
};

/// TODO dragging tabs
/// TODO allow for buttons beside the tabs
/// TODO tab commands
///
/// The upper tabs pane
#[derive(Clone)]
pub struct TabsTop {
    pub pane: ParentPane,

    /// All the elements, their names, and their open functions
    //                      (ElementID, name,   on_open_fn)
    pub els: Rc<RefCell<Vec<(ElementID, String, OnOpenFn)>>>,

    /// the selected tab
    pub selected: Rc<RefCell<Option<usize>>>,
    /// the prefix for the tab names
    pub tab_prefix: Rc<RefCell<String>>,
    /// the suffix for the tab names
    pub tab_suffix: Rc<RefCell<String>>,
    /// the style for the highlighted tab
    pub highlight_style: Rc<RefCell<Style>>,
    /// the style for the normal tabs
    pub normal_style: Rc<RefCell<Style>>,

    /// parallel to `els`: whether the tab's close button is enabled
    pub closeables: Rc<RefCell<Vec<bool>>>,
    /// parallel to `els`: close button callbacks
    pub close_fns: Rc<RefCell<Vec<Option<OnCloseFn>>>>,
    /// foreground colour of an enabled close button (its background follows
    /// the tab's own style so it does not punch a hole in the tab)
    pub close_fg: Rc<RefCell<Color>>,
    /// foreground colour of a disabled close button
    pub close_disabled_fg: Rc<RefCell<Color>>,

    /// horizontal scroll offset in chars, for when the tabs overflow the pane
    pub scroll_x: Rc<RefCell<usize>>,

    pub is_dirty: Rc<RefCell<bool>>,
    pub cached_drawing: Rc<RefCell<Vec<DrawChPos>>>,
}

pub type OnOpenFn = Option<Box<dyn FnOnce()>>;
pub type OnCloseFn = Box<dyn Fn()>;

/// Width in chars of the close button drawn after every tab name.
pub const TAB_CLOSE_WIDTH: usize = 1;
/// The close button glyph.
pub const TAB_CLOSE_MARKER: &str = "x";
/// Chars scrolled per horizontal wheel notch.
pub const TAB_SCROLL_CHARS: usize = 3;

impl TabsTop {
    const KIND: &'static str = "tabs_top";

    #[allow(clippy::type_complexity)]
    pub fn new(ctx: &Context, els: Rc<RefCell<Vec<(ElementID, String, OnOpenFn)>>>) -> Self {
        let tt = Self {
            pane: ParentPane::new(ctx, Self::KIND),
            els,
            selected: Rc::new(RefCell::new(None)),
            tab_prefix: Rc::new(RefCell::new(" ".to_string())),
            tab_suffix: Rc::new(RefCell::new(" ".to_string())),
            highlight_style: Rc::new(RefCell::new(
                Style::default_const()
                    .with_bg(Color::LIGHT_BLUE)
                    .with_fg(Color::BLACK),
            )),
            normal_style: Rc::new(RefCell::new(
                Style::default_const()
                    .with_bg(Color::LIGHT_YELLOW)
                    .with_fg(Color::BLACK),
            )),
            closeables: Rc::new(RefCell::new(Vec::new())),
            close_fns: Rc::new(RefCell::new(Vec::new())),
            close_fg: Rc::new(RefCell::new(Color::BLACK)),
            close_disabled_fg: Rc::new(RefCell::new(Color::GREY10)),
            scroll_x: Rc::new(RefCell::new(0)),
            is_dirty: Rc::new(RefCell::new(true)),
            cached_drawing: Rc::new(RefCell::new(Vec::new())),
        };

        // set the height/width of the tabs top
        tt.pane.pane.set_dyn_height(DynVal::new_fixed(1));
        tt.pane.pane.set_dyn_width(DynVal::FULL);
        tt
    }

    /// get the names with the prefix/suffixes
    pub fn get_full_names(&self) -> Vec<String> {
        let mut names = Vec::new();
        let prefix = self.tab_prefix.borrow().clone();
        let suffix = self.tab_suffix.borrow().clone();
        for (_, name, _) in self.els.borrow().iter() {
            let mut full_name = prefix.clone();
            full_name.push_str(name);
            full_name.push_str(&suffix);
            names.push(full_name);
        }
        names
    }

    pub fn push<S: Into<String>>(&self, el: ElementID, name: S, on_open_fn: OnOpenFn) {
        self.push_full(el, name, on_open_fn, false, None);
    }

    /// Push a tab together with its close button configuration.
    pub fn push_full<S: Into<String>>(
        &self, el: ElementID, name: S, on_open_fn: OnOpenFn, closeable: bool,
        on_close_fn: Option<OnCloseFn>,
    ) {
        self.els.borrow_mut().push((el, name.into(), on_open_fn));
        self.closeables.borrow_mut().push(closeable);
        self.close_fns.borrow_mut().push(on_close_fn);
        self.is_dirty.replace(true);
    }

    /// Enable or disable a tab's close button (a disabled button is drawn
    /// greyed out and ignores clicks).
    pub fn set_closeable(&self, idx: usize, closeable: bool) {
        if let Some(flag) = self.closeables.borrow_mut().get_mut(idx) {
            if *flag != closeable {
                *flag = closeable;
                self.is_dirty.replace(true);
            }
        }
    }

    /// Replace a tab's name.
    pub fn set_name<S: Into<String>>(&self, idx: usize, name: S) {
        let name = name.into();
        if let Some((_, current, _)) = self.els.borrow_mut().get_mut(idx) {
            if *current != name {
                *current = name;
                self.is_dirty.replace(true);
            }
        }
    }

    pub fn insert<S: Into<String>>(&self, idx: usize, el: ElementID, name: S) {
        self.els.borrow_mut().insert(idx, (el, name.into(), None));
        self.closeables.borrow_mut().insert(idx, false);
        self.close_fns.borrow_mut().insert(idx, None);
        self.is_dirty.replace(true);
    }

    pub fn remove(&self, idx: usize) -> ElementID {
        let (el_id, _, _) = self.els.borrow_mut().remove(idx);
        if idx < self.closeables.borrow().len() {
            self.closeables.borrow_mut().remove(idx);
        }
        if idx < self.close_fns.borrow().len() {
            self.close_fns.borrow_mut().remove(idx);
        }
        self.is_dirty.replace(true);
        el_id
    }

    pub fn clear(&self) {
        self.is_dirty.replace(true);
        self.els.borrow_mut().clear();
        self.closeables.borrow_mut().clear();
        self.close_fns.borrow_mut().clear();
    }

    /// Total width of all tabs including their close buttons.
    fn total_width(&self) -> usize {
        let len = self.els.borrow().len();
        (0..len).map(|i| self.tab_width(i)).sum()
    }

    /// Scroll offset clamped to the tab row and the pane width.
    fn visible_offset(&self, view_width: usize) -> usize {
        let max = self.total_width().saturating_sub(view_width);
        (*self.scroll_x.borrow()).min(max)
    }

    /// Scroll the tab row horizontally by `delta` chars, clamped to its ends.
    fn scroll_by(&self, delta: isize, view_width: usize) {
        let max = self.total_width().saturating_sub(view_width);
        let mut offset = self.scroll_x.borrow_mut();
        let new = (*offset as isize + delta).clamp(0, max as isize) as usize;
        if new != *offset {
            *offset = new;
            self.is_dirty.replace(true);
        }
    }

    /// X span of a tab: its full name plus the close button.
    fn tab_width(&self, idx: usize) -> usize {
        let prefix = self.tab_prefix.borrow();
        let suffix = self.tab_suffix.borrow();
        let name_len = self
            .els
            .borrow()
            .get(idx)
            .map_or(0, |(_, name, _)| name.chars().count());
        prefix.chars().count() + name_len + suffix.chars().count() + TAB_CLOSE_WIDTH
    }

    pub fn get_selected_id(&self) -> Option<ElementID> {
        let i = *self.selected.borrow();
        if let Some(i) = i {
            self.els.borrow().get(i).map(|(id, _, _)| id.clone())
        } else {
            None
        }
    }
}

/// Append `text`, whose first char sits at absolute x `start`, clipped to the
/// visible window `[offset, offset + width)` and drawn at element-relative x.
fn push_clipped(
    chs: &mut Vec<DrawChPos>, text: &str, start: usize, offset: usize, width: usize, style: Style,
) {
    let end = start + text.chars().count();
    let vis_start = start.max(offset);
    let vis_end = end.min(offset.saturating_add(width));
    if vis_start >= vis_end {
        return;
    }
    let s: String = text
        .chars()
        .skip(vis_start - start)
        .take(vis_end - vis_start)
        .collect();
    chs.extend(DrawChPos::new_from_string(s, (vis_start - offset) as u16, 0, style).0);
}

#[yeehaw_derive::impl_element_from(pane)]
impl Element for TabsTop {
    fn receive_event(&self, ctx: &Context, ev: Event) -> (bool, EventResponses) {
        #[allow(clippy::single_match)]
        match ev {
            Event::Mouse(ref me) => {
                let width = usize::from(me.dr.size.width);
                let delta = match me.kind {
                    MouseEventKind::ScrollLeft => Some(-(TAB_SCROLL_CHARS as isize)),
                    MouseEventKind::ScrollRight => Some(TAB_SCROLL_CHARS as isize),
                    _ => None,
                };
                if let Some(delta) = delta {
                    if self.total_width() > width {
                        self.scroll_by(delta, width);
                        return (true, EventResponses::default());
                    }
                }
                if let MouseEventKind::Up(MouseButton::Left) = me.kind {
                    let x = (me.column as usize).saturating_add(self.visible_offset(width));
                    let y = me.row as usize;
                    if y == 0 {
                        let mut pos = 0usize;
                        for i in 0..self.els.borrow().len() {
                            let width = self.tab_width(i);
                            if x >= pos && x < pos + width {
                                let closeable =
                                    self.closeables.borrow().get(i).copied().unwrap_or(false);
                                if closeable && x + TAB_CLOSE_WIDTH >= pos + width {
                                    // Close button click. Take the callback out
                                    // of the borrow before invoking it: the
                                    // callback mutates the tab list.
                                    let close_fn = self
                                        .close_fns
                                        .borrow_mut()
                                        .get_mut(i)
                                        .and_then(Option::take);
                                    if let Some(close_fn) = close_fn {
                                        close_fn();
                                    }
                                    return (true, EventResponses::default());
                                }
                                *self.selected.borrow_mut() = Some(i);
                                let (_, resps) = self.pane.receive_event(ctx, ev);
                                self.is_dirty.replace(true);
                                return (true, resps);
                            }
                            pos += width;
                        }
                    }
                }
            }
            _ => {}
        }
        self.pane.receive_event(ctx, ev)
    }
    fn drawing(&self, ctx: &Context, dr: &DrawRegion, force_update: bool) -> Vec<DrawUpdate> {
        // set the names of the tabs
        let mut upds = self.pane.drawing(ctx, dr, force_update);
        if !force_update && !*self.is_dirty.borrow() {
            return upds;
        }
        let width = usize::from(dr.size.width);
        let offset = self.visible_offset(width);
        let mut chs = Vec::new();
        let mut pos = 0usize;
        let selected = *self.selected.borrow();
        for i in 0..self.els.borrow().len() {
            let (name_, closeable) = {
                let els = self.els.borrow();
                let closeable = self.closeables.borrow().get(i).copied().unwrap_or(false);
                (els[i].1.clone(), closeable)
            };

            let mut name = self.tab_prefix.borrow().clone();
            name.push_str(&name_);
            name.push_str(&self.tab_suffix.borrow());

            let style = if selected == Some(i) {
                self.highlight_style.borrow().clone()
            } else {
                self.normal_style.borrow().clone()
            };
            let name_len = name.chars().count();
            push_clipped(&mut chs, &name, pos, offset, width, style.clone());
            pos += name_len;

            // Reuse the tab's own style (and therefore its background) and
            // only override the foreground.
            let close_style = if closeable {
                style.clone().with_fg(self.close_fg.borrow().clone())
            } else {
                style
                    .clone()
                    .with_fg(self.close_disabled_fg.borrow().clone())
            };
            push_clipped(&mut chs, TAB_CLOSE_MARKER, pos, offset, width, close_style);
            pos += TAB_CLOSE_WIDTH;
        }
        // Blank out the rest of the row: names change (a stale tab's countdown
        // shrinks), so a shorter row would otherwise leave old glyphs behind.
        let end = pos.min(offset.saturating_add(width)).saturating_sub(offset);
        if end < width {
            let pad = " ".repeat(width - end);
            chs.extend(DrawChPos::new_from_string(pad, end as u16, 0, Style::default_const()).0);
        }
        self.is_dirty.replace(false);
        // NOTE extend instead of update as we already have an update (don't want to overwrite)
        let upd = DrawUpdate::extend(chs);
        upds.push(upd);
        upds
    }
}

#[derive(Clone)]
pub struct Tabs {
    pub pane: VerticalStack,
    pub tabs_top: TabsTop,
    #[allow(clippy::type_complexity)]
    pub lower: ParentPane,
}

impl Tabs {
    const KIND: &'static str = "tabs";
    const LOWER_KIND: &'static str = "tabs_lower";

    pub fn new(ctx: &Context) -> Self {
        let tabs_top = TabsTop::new(ctx, Rc::new(RefCell::new(Vec::new())));
        let lower = ParentPane::new(ctx, Self::LOWER_KIND);

        let pane = VerticalStack::new_with_kind(ctx, Self::KIND);
        pane.push(Box::new(tabs_top.clone()));
        pane.push(Box::new(lower.clone()));
        Self {
            pane,
            tabs_top,
            lower,
        }
    }

    /// add an element to the end of the stack resizing the other elements
    /// in order to fit the new element
    pub fn push<S: Into<String>>(&self, el: Box<dyn Element>, name: S) {
        self.push_with_on_open_fn(el, name, None)
    }

    /// Push a tab with a close button. A disabled close button is drawn
    /// greyed out and ignores clicks.
    pub fn push_with_close<S: Into<String>>(
        &self, el: Box<dyn Element>, name: S, closeable: bool, on_close_fn: Option<OnCloseFn>,
    ) {
        Self::sanitize_el_location(&*el);
        self.tabs_top
            .push_full(el.id(), name.into(), None, closeable, on_close_fn);
        self.lower.add_element(el.clone());
        let idx = self.tabs_top.els.borrow().len() - 1;
        if self.tabs_top.selected.borrow().is_none() {
            self.tabs_top.selected.replace(Some(idx));
            self.set_tab_view_pane(None, Some(idx));
        } else {
            el.set_visible(false);
            el.set_focused(false);
        }
    }

    /// Enable or disable a tab's close button.
    pub fn set_closeable(&self, idx: usize, closeable: bool) {
        self.tabs_top.set_closeable(idx, closeable);
    }

    /// Replace a tab's name.
    pub fn set_name<S: Into<String>>(&self, idx: usize, name: S) {
        self.tabs_top.set_name(idx, name);
    }

    /// add an element to the end of the stack resizing the other elements
    /// in order to fit the new element
    pub fn push_with_on_open_fn<S: Into<String>>(
        &self, el: Box<dyn Element>, name: S, on_open_fn: OnOpenFn,
    ) {
        Self::sanitize_el_location(&*el);
        self.tabs_top.push(el.id(), name.into(), on_open_fn);
        self.lower.add_element(el.clone());
        let idx = self.tabs_top.els.borrow().len() - 1;
        if self.tabs_top.selected.borrow().is_none() {
            self.tabs_top.selected.replace(Some(idx));
            self.set_tab_view_pane(None, Some(idx));
        } else {
            el.set_visible(false);
            el.set_focused(false);
        }
    }

    pub fn insert<S: Into<String>>(&self, idx: usize, el: Box<dyn Element>, name: S) {
        Self::sanitize_el_location(&*el);

        let mut unfocus_old = false;
        if let Some(old_idx) = *self.tabs_top.selected.borrow() {
            if idx == old_idx {
                unfocus_old = true;
            }
        }
        if unfocus_old {
            if let Some(old_id) = self.tabs_top.get_selected_id() {
                if let Some(old_el) = self.lower.get_element(&old_id) {
                    old_el.set_visible(false);
                    old_el.set_focused(false);
                }
            }
        }

        self.tabs_top.insert(idx, el.id(), name.into());
        self.lower.add_element(el.clone());
        if self.tabs_top.selected.borrow().is_none() {
            self.tabs_top.selected.replace(Some(idx));
            self.set_tab_view_pane(None, Some(idx));
        } else if *self.tabs_top.selected.borrow() == Some(idx) {
            el.set_visible(true);
        } else {
            el.set_visible(false);
            el.set_focused(false);
        }
    }

    pub fn remove(&self, idx: usize) {
        let el_id = self.tabs_top.remove(idx);
        self.lower.remove_element(&el_id);
        // Keep the selection on a tab that still exists.
        let old_selected = *self.tabs_top.selected.borrow();
        let len = self.tabs_top.els.borrow().len();
        let new_selected = match old_selected {
            None => None,
            Some(_) if len == 0 => None,
            Some(sel) if sel == idx => Some(idx.min(len - 1)),
            Some(sel) if sel > idx => Some(sel - 1),
            Some(sel) => Some(sel),
        };
        *self.tabs_top.selected.borrow_mut() = new_selected;
        // When the selected tab was the one removed, a different element now
        // occupies that slot and still needs showing; otherwise the selection
        // moved but the element it points at is unchanged.
        if old_selected == Some(idx) {
            self.set_tab_view_pane(None, new_selected);
        }
    }

    pub fn clear(&self) {
        self.tabs_top.clear();
        self.lower.clear_elements();
    }

    fn sanitize_el_location(el: &dyn Element) {
        let mut loc = el.get_dyn_location_set().clone();
        loc.set_start_x(0);
        loc.set_end_x(DynVal::FULL);
        loc.set_start_y(0);
        loc.set_end_y(DynVal::FULL);
        el.set_dyn_location_set(loc); // set loc without triggering hooks
    }

    pub fn set_tab_view_pane(&self, old_idx: Option<usize>, new_idx: Option<usize>) {
        if let Some(idx) = old_idx {
            if let Some((old_id, _, _)) = self.tabs_top.els.borrow().get(idx) {
                self.lower.eo.hide_element(old_id);
            }
        }

        if let Some(idx) = new_idx {
            if let Some((new_id, _, on_open_fn)) = self.tabs_top.els.borrow_mut().get_mut(idx) {
                self.lower.eo.unhide_element(new_id);
                if let Some(on_open_fn) = on_open_fn.take() {
                    on_open_fn();
                }
            }
        }
    }

    pub fn select(&self, idx: usize) {
        let start_selected = *self.tabs_top.selected.borrow();
        *self.tabs_top.selected.borrow_mut() = Some(idx);
        self.set_tab_view_pane(start_selected, Some(idx));
    }
}

#[yeehaw_derive::impl_element_from(pane)]
impl Element for Tabs {
    fn receive_event(&self, ctx: &Context, ev: Event) -> (bool, EventResponses) {
        let start_selected = *self.tabs_top.selected.borrow();
        let (captured, resps) = self.pane.receive_event(ctx, ev.clone());
        let end_selected = *self.tabs_top.selected.borrow();
        if start_selected != end_selected {
            self.set_tab_view_pane(start_selected, end_selected);
        }
        (captured, resps)
    }
}
