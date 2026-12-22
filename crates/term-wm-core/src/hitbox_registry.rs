use std::sync::atomic::{AtomicU64, Ordering};

use term_wm_layout_engine::{LayoutRect, MousePosition};

use crate::chrome::ChromeTarget;
use crate::window::{LayerId, OverlayKey, WindowKey};

/// Globally unique opaque identifier for a clickable surface / widget.
///
/// Assigned once at entity construction time and never changes across frames.
/// The `HitboxRegistry` stores only these IDs — no domain knowledge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct HitboxId(pub u64);

impl HitboxId {
    pub fn new() -> Self {
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        Self(NEXT_ID.fetch_add(1, Ordering::Relaxed))
    }
}

impl Default for HitboxId {
    fn default() -> Self {
        Self::new()
    }
}

/// Identifies which component instance owns a hitbox entry.
///
/// Every registered hitbox must have exactly one owner. The `dispatch_mouse`
/// function uses this tag to route events directly to the owning component
/// in O(1) — no iteration over handle lists, no `content_hitbox_id == id`
/// equality checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComponentOwner {
    /// Hitbox belongs to a window's component tree.
    Window(WindowKey),
    /// Hitbox belongs to an overlay (command palette, help, confirm dialog).
    Overlay(OverlayKey),
    /// Hitbox belongs to a system layer (panels, FAB, notification area).
    Layer(LayerId),
    /// Strongly-typed chrome element (resize edge, drag handle, button, split).
    Chrome(ChromeTarget),
    /// Test-only owner for standalone component unit tests.
    /// Unconditional so integration tests in tests/*.rs can reference it.
    Test,
}

/// Maximum depth of nested clipping containers (ScrollViews, overlay bounds,
/// etc.) that the registry supports without heap allocation.
///
/// Depth ≤ 5: In practice, no UI nests more than 4–5 *clipping* boundaries.
/// Layout-only containers (padding, margins, rows, columns) do not clip;
/// only scrollable or bounded containers create clip rects. A button inside
/// a List inside a ScrollView inside a floating Window inside an Overlay
/// is already an extreme case at depth 4. We set the inline capacity to 8
/// to leave a generous safety margin while keeping the entire struct
/// stack-allocated in the common case.
const CLIP_STACK_INLINE_CAPACITY: usize = 8;

/// Opaque snapshot from [`HitboxRegistry::checkpoint`], consumed by
/// [`HitboxRegistry::rollback`].
#[derive(Debug, Clone, Copy)]
pub struct HitboxCheckpoint {
    entries: usize,
    overlay_entries: usize,
    clip_depth: usize,
    active_owner: Option<ComponentOwner>,
}

/// A single entry in the hitbox registry.
#[derive(Debug, Clone, Copy)]
pub struct HitboxEntry {
    pub id: HitboxId,
    /// The component that owns this hitbox — NEVER optional.
    pub owner: ComponentOwner,
    /// Absolute screen coordinates (post-clip intersection).
    pub area: LayoutRect,
}

/// Flat, data-oriented hit-test registry rebuilt every frame.
///
/// Populated during the render pass: components call `register()` to
/// declare their clickable areas, and scroll containers use `push_clip` /
/// `pop_clip` to clip child registrations to their visible viewport.
///
/// At event time, `hit_test()` does a single O(n) reverse scan over a
/// dense array of `HitboxEntry` — no tree walk, no vtable dispatch,
/// no coordinate mutation.
#[derive(Debug, Clone)]
pub struct HitboxRegistry {
    /// Standard hitboxes: windows, chrome, layers.
    entries: Vec<HitboxEntry>,
    /// Overlay hitboxes: checked FIRST by hit_test, highest Z-layer.
    /// Modal overlays register a full-screen blocker here.
    overlay_entries: Vec<HitboxEntry>,
    /// Active clip rects from scroll containers.  Inline storage avoids
    /// heap allocation for the common case (depth ≤ 5). Falls back to heap
    /// only in pathological nesting > CLIP_STACK_INLINE_CAPACITY levels deep.
    clip_stack: smallvec::SmallVec<[LayoutRect; CLIP_STACK_INLINE_CAPACITY]>,
    /// The component owner currently being populated. Set via
    /// `set_active_owner()` before each render unit. `register()` panics
    /// if this is `None`, ensuring every entry has a concrete owner.
    active_owner: Option<ComponentOwner>,
}

impl HitboxRegistry {
    pub fn new() -> Self {
        Self {
            entries: Vec::new(),
            overlay_entries: Vec::new(),
            clip_stack: smallvec::SmallVec::new(),
            active_owner: None,
        }
    }

    /// Create a registry pre-configured with an active owner.
    /// Use for scratch/offscreen registries that will be merged
    /// into the main registry after rendering.
    pub fn with_owner(owner: ComponentOwner) -> Self {
        Self {
            entries: Vec::new(),
            overlay_entries: Vec::new(),
            clip_stack: smallvec::SmallVec::new(),
            active_owner: Some(owner),
        }
    }

    /// Reset for a new frame.  Clears entries, clip stack, and active owner.
    pub fn clear(&mut self) {
        self.entries.clear();
        self.overlay_entries.clear();
        self.clip_stack.clear();
    }

    /// Snapshot the current entry/clip depths so a discarded render
    /// pass can be rolled back with [`Self::rollback`]. Entries are
    /// append-only between checkpoint and rollback, so truncation
    /// restores the exact prior state.
    pub fn checkpoint(&self) -> HitboxCheckpoint {
        HitboxCheckpoint {
            entries: self.entries.len(),
            overlay_entries: self.overlay_entries.len(),
            clip_depth: self.clip_stack.len(),
            active_owner: self.active_owner,
        }
    }

    /// Truncate back to a [`Self::checkpoint`] snapshot, discarding
    /// every entry registered since it was taken.
    pub fn rollback(&mut self, checkpoint: HitboxCheckpoint) {
        self.entries
            .truncate(checkpoint.entries.min(self.entries.len()));
        self.overlay_entries
            .truncate(checkpoint.overlay_entries.min(self.overlay_entries.len()));
        self.clip_stack
            .truncate(checkpoint.clip_depth.min(self.clip_stack.len()));
        self.active_owner = checkpoint.active_owner;
    }

    /// Register a clickable area with an explicit owner.
    /// Atomic — no stateful `set_active_owner` needed.
    ///
    /// The `area` is intersected with the current clip stack before storing.
    /// If the intersection yields an empty rect, the entry is skipped entirely.
    /// This means scrolled-off components simply don't appear in the registry
    /// — no `rect_contains` needed at event time.
    pub fn register(&mut self, id: HitboxId, owner: ComponentOwner, area: LayoutRect) {
        let mut clipped = area;
        for clip in &self.clip_stack {
            clipped = clipped.clamp(*clip);
        }
        if clipped.width == 0 || clipped.height == 0 {
            return;
        }
        let entry = HitboxEntry {
            id,
            owner,
            area: clipped,
        };
        if matches!(owner, ComponentOwner::Overlay(_)) {
            self.overlay_entries.push(entry);
        } else {
            self.entries.push(entry);
        }
    }

    /// Register a clickable area using the registry's `active_owner`.
    ///
    /// Panics if `active_owner` is `None` — callers must ensure the registry
    /// was created via `with_owner()` or had `set_active_owner()` called.
    /// The `area` is clipped and culled identically to [`Self::register`].
    pub fn register_active(&mut self, id: HitboxId, area: LayoutRect) {
        let owner = self
            .active_owner
            .expect("register_active called without active_owner");
        self.register(id, owner, area);
    }

    /// Push a clip rect (called by `ScrollViewComponent` before rendering
    /// children).  All subsequent `register()` calls will intersect their
    /// area with this rect.  Stacks: `ScrollView → child → grandchild`.
    pub fn push_clip(&mut self, rect: LayoutRect) {
        self.clip_stack.push(rect);
    }

    /// Pop the active clip rect (called by `ScrollViewComponent` after
    /// rendering children).
    ///
    /// # Panics
    /// Panics if the clip stack is empty (mismatched push/pop).
    pub fn pop_clip(&mut self) {
        self.clip_stack
            .pop()
            .expect("clip_stack pop without matching push");
    }

    /// Query: reverse scan (front-to-back = top-most first) for the top-most
    /// entry whose area contains `position`. Returns the `HitboxId`, its
    /// `ComponentOwner`, and its exact screen-space `Rect` if found.
    ///
    /// Entries are registered in render order (back-to-front), so iterating
    /// in reverse yields the top-most (last-rendered, highest z-order) match.
    pub fn hit_test(
        &self,
        position: MousePosition,
    ) -> Option<(HitboxId, ComponentOwner, LayoutRect)> {
        // 1. Overlay entries first (LIFO — last-registered overlay wins)
        if let Some(entry) = self
            .overlay_entries
            .iter()
            .rev()
            .find(|entry| position.is_inside(entry.area))
        {
            return Some((entry.id, entry.owner, entry.area));
        }
        // 2. Standard entries second (LIFO — last-registered child wins over parent)
        self.entries
            .iter()
            .rev()
            .find(|entry| position.is_inside(entry.area))
            .map(|entry| (entry.id, entry.owner, entry.area))
    }

    /// Like `hit_test`, but accepts a filter predicate and checks overlay
    /// then standard entries. Returns the first entry for which the predicate
    /// returns `true`.
    pub fn hit_test_filtered(
        &self,
        position: MousePosition,
        filter: impl Fn(&ComponentOwner) -> bool,
    ) -> Option<(HitboxId, ComponentOwner, LayoutRect)> {
        for entry in self.overlay_entries.iter().rev() {
            if position.is_inside(entry.area) && filter(&entry.owner) {
                return Some((entry.id, entry.owner, entry.area));
            }
        }
        for entry in self.entries.iter().rev() {
            if position.is_inside(entry.area) && filter(&entry.owner) {
                return Some((entry.id, entry.owner, entry.area));
            }
        }
        None
    }

    /// Returns ALL entries (overlay then standard) whose area contains `position`,
    /// in reverse-registration order (topmost first).
    pub fn hit_test_all(
        &self,
        position: MousePosition,
    ) -> impl Iterator<Item = (HitboxId, ComponentOwner, LayoutRect)> + '_ {
        self.overlay_entries
            .iter()
            .rev()
            .chain(self.entries.iter().rev())
            .filter(move |entry| position.is_inside(entry.area))
            .map(|entry| (entry.id, entry.owner, entry.area))
    }

    /// Returns the number of registered entries (for diagnostics / metrics).
    pub fn len(&self) -> usize {
        self.entries.len() + self.overlay_entries.len()
    }

    /// Returns `true` if no entries are registered.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty() && self.overlay_entries.is_empty()
    }

    /// Atomically swap all entries with another registry.
    ///
    /// O(1) — moves the internal `Vec`s, preserving Z-ordering from the source.
    /// Useful for transferring the frame's render-time registry to a dispatch
    /// registry without copying or re-scanning.
    pub fn swap_entries(&mut self, other: &mut Self) {
        std::mem::swap(&mut self.entries, &mut other.entries);
        std::mem::swap(&mut self.overlay_entries, &mut other.overlay_entries);
        std::mem::swap(&mut self.clip_stack, &mut other.clip_stack);
        std::mem::swap(&mut self.active_owner, &mut other.active_owner);
    }

    /// Merge all entries from another registry into this one.
    ///
    /// Appends entries from `other` to `self`, preserving Z-ordering.
    /// The source registry is consumed (entries moved, not copied).
    pub fn merge(&mut self, other: Self) {
        for entry in other.entries {
            let mut clipped = entry.area;
            for clip in &self.clip_stack {
                clipped = clipped.clamp(*clip);
            }
            if clipped.width == 0 || clipped.height == 0 {
                continue;
            }
            self.entries.push(HitboxEntry {
                id: entry.id,
                owner: entry.owner,
                area: clipped,
            });
        }
        for entry in other.overlay_entries {
            let mut clipped = entry.area;
            for clip in &self.clip_stack {
                clipped = clipped.clamp(*clip);
            }
            if clipped.width == 0 || clipped.height == 0 {
                continue;
            }
            self.overlay_entries.push(HitboxEntry {
                id: entry.id,
                owner: entry.owner,
                area: clipped,
            });
        }
    }

    /// Merge entries from a scratch registry, applying a spatial translation
    /// vector and clipping against a target viewport bounds.
    pub fn merge_with_transform(
        &mut self,
        mut other: Self,
        translation_x: i32,
        translation_y: i32,
        viewport: LayoutRect,
    ) {
        for mut entry in other.entries.drain(..) {
            entry.area.x = entry.area.x.saturating_add(translation_x);
            entry.area.y = entry.area.y.saturating_add(translation_y);
            let mut clipped = entry.area;
            // Clip against the viewport and any active clip rects
            clipped = clipped.clamp(viewport);
            for clip in &self.clip_stack {
                clipped = clipped.clamp(*clip);
            }
            if clipped.width == 0 || clipped.height == 0 {
                continue;
            }
            self.entries.push(HitboxEntry {
                id: entry.id,
                owner: entry.owner,
                area: clipped,
            });
        }
        for mut entry in other.overlay_entries.drain(..) {
            entry.area.x = entry.area.x.saturating_add(translation_x);
            entry.area.y = entry.area.y.saturating_add(translation_y);
            let mut clipped = entry.area;
            clipped = clipped.clamp(viewport);
            for clip in &self.clip_stack {
                clipped = clipped.clamp(*clip);
            }
            if clipped.width == 0 || clipped.height == 0 {
                continue;
            }
            self.overlay_entries.push(HitboxEntry {
                id: entry.id,
                owner: entry.owner,
                area: clipped,
            });
        }
    }
}

impl Default for HitboxRegistry {
    fn default() -> Self {
        Self::new()
    }
}

#[allow(clippy::unwrap_used)]
#[cfg(test)]
mod tests {
    use super::*;
    use term_wm_layout_engine::CoordSpace;

    fn screen_pos(col: i16, row: i16) -> MousePosition {
        MousePosition {
            column: col,
            row,
            space: CoordSpace::Screen,
        }
    }

    #[test]
    fn register_and_hit() {
        let mut reg = HitboxRegistry::new();
        let id = HitboxId::new();
        reg.register(
            id,
            ComponentOwner::Test,
            LayoutRect {
                x: 0,
                y: 0,
                width: 10,
                height: 10,
            },
        );
        let result = reg.hit_test(screen_pos(5, 5));
        assert!(result.is_some());
        let (hit_id, owner, _rect) = result.unwrap();
        assert_eq!(hit_id, id);
        assert_eq!(owner, ComponentOwner::Test);
    }

    #[test]
    fn miss_outside_area() {
        let mut reg = HitboxRegistry::new();
        let id = HitboxId::new();
        reg.register(
            id,
            ComponentOwner::Test,
            LayoutRect {
                x: 0,
                y: 0,
                width: 10,
                height: 10,
            },
        );
        assert!(reg.hit_test(screen_pos(20, 20)).is_none());
    }

    #[test]
    fn front_to_back_priority() {
        let mut reg = HitboxRegistry::new();
        let id1 = HitboxId::new();
        let id2 = HitboxId::new();
        reg.register(
            id1,
            ComponentOwner::Test,
            LayoutRect {
                x: 0,
                y: 0,
                width: 20,
                height: 20,
            },
        );
        reg.register(
            id2,
            ComponentOwner::Test,
            LayoutRect {
                x: 5,
                y: 5,
                width: 10,
                height: 10,
            },
        );
        let (hit, _owner, _rect) = reg.hit_test(screen_pos(7, 7)).unwrap();
        assert_eq!(hit, id2);
    }

    #[test]
    fn clip_rect_culls_entries() {
        let mut reg = HitboxRegistry::new();
        reg.push_clip(LayoutRect {
            x: 0,
            y: 0,
            width: 10,
            height: 10,
        });
        let id = HitboxId::new();
        reg.register(
            id,
            ComponentOwner::Test,
            LayoutRect {
                x: 20,
                y: 20,
                width: 5,
                height: 5,
            },
        );
        assert!(reg.is_empty());
        reg.pop_clip();
    }

    #[test]
    fn clip_rect_intersects_partial_overlap() {
        let mut reg = HitboxRegistry::new();
        reg.push_clip(LayoutRect {
            x: 0,
            y: 0,
            width: 10,
            height: 10,
        });
        let id = HitboxId::new();
        reg.register(
            id,
            ComponentOwner::Test,
            LayoutRect {
                x: 5,
                y: 5,
                width: 20,
                height: 20,
            },
        );
        assert_eq!(reg.len(), 1);
        let (hit, _owner, _rect) = reg.hit_test(screen_pos(7, 7)).unwrap();
        assert_eq!(hit, id);
        assert!(reg.hit_test(screen_pos(15, 15)).is_none());
        reg.pop_clip();
    }

    #[test]
    fn merge_clips_against_active_clip_stack() {
        let mut main = HitboxRegistry::new();
        // Push a managed-area clip (x=0, width=20)
        main.push_clip(LayoutRect {
            x: 0,
            y: 0,
            width: 20,
            height: 20,
        });

        // Create a sub-registry with an entry that extends off-screen left
        let mut sub = HitboxRegistry::new();
        sub.register(
            HitboxId::new(),
            ComponentOwner::Test,
            LayoutRect {
                x: -5,
                y: 2,
                width: 30,
                height: 10,
            },
        );

        // Merge — the entry should be clipped to x=0, width=15 (right edge
        // at -5+30=25, clipped to min(25,20)=20, width = 20-0 = 15)
        main.merge(sub);

        assert_eq!(main.len(), 1, "clipped entry should survive merge");
        // Column 0 (inside clipped area) → must hit
        assert!(main.hit_test(screen_pos(0, 5)).is_some());
        // Column 14 (inside clipped area, 20-1... actually 15-1=14)
        assert!(main.hit_test(screen_pos(14, 5)).is_some());
        // Column 15 IS inside the clipped area [0, 20)
        assert!(
            main.hit_test(screen_pos(15, 5)).is_some(),
            "click at col 15 SHOULD hit; clipped width is 20 (right edge at 20)"
        );

        // Column 20 is at the right edge of clipped area (semi-open [0,20))
        assert!(
            main.hit_test(screen_pos(20, 5)).is_none(),
            "click at col 20 should NOT hit; width was clipped from 30 to 20"
        );

        main.pop_clip();
    }

    #[test]
    fn nested_clip_stack_culls_fully_occluded() {
        let mut reg = HitboxRegistry::new();
        reg.push_clip(LayoutRect {
            x: 0,
            y: 0,
            width: 50,
            height: 50,
        });
        reg.push_clip(LayoutRect {
            x: 10,
            y: 10,
            width: 20,
            height: 20,
        });
        let id = HitboxId::new();
        reg.register(
            id,
            ComponentOwner::Test,
            LayoutRect {
                x: 0,
                y: 0,
                width: 5,
                height: 5,
            },
        );
        assert!(reg.is_empty());
        reg.pop_clip();
        reg.pop_clip();
    }

    #[test]
    fn nested_clip_stack_partial_intersection() {
        let mut reg = HitboxRegistry::new();
        reg.push_clip(LayoutRect {
            x: 0,
            y: 0,
            width: 50,
            height: 50,
        });
        reg.push_clip(LayoutRect {
            x: 10,
            y: 10,
            width: 20,
            height: 20,
        });
        let id = HitboxId::new();
        reg.register(
            id,
            ComponentOwner::Test,
            LayoutRect {
                x: 5,
                y: 5,
                width: 10,
                height: 10,
            },
        );
        assert_eq!(reg.len(), 1);
        let entry = reg.entries[0];
        assert_eq!(entry.area.x, 10);
        assert_eq!(entry.area.y, 10);
        assert_eq!(entry.area.width, 5);
        assert_eq!(entry.area.height, 5);
        reg.pop_clip();
        reg.pop_clip();
    }

    #[test]
    fn clear_resets_state() {
        let mut reg = HitboxRegistry::new();
        reg.push_clip(LayoutRect {
            x: 0,
            y: 0,
            width: 10,
            height: 10,
        });
        let id = HitboxId::new();
        reg.register(
            id,
            ComponentOwner::Test,
            LayoutRect {
                x: 0,
                y: 0,
                width: 5,
                height: 5,
            },
        );
        assert_eq!(reg.len(), 1);
        reg.clear();
        assert!(reg.is_empty());
        assert!(reg.clip_stack.is_empty());
    }

    #[test]
    #[should_panic(expected = "clip_stack pop without matching push")]
    fn pop_empty_clip_panics() {
        let mut reg = HitboxRegistry::new();
        reg.pop_clip();
    }

    #[test]
    #[should_panic(expected = "register_active called without active_owner")]
    fn register_active_panics_without_owner() {
        let mut reg = HitboxRegistry::new();
        reg.register_active(
            HitboxId::new(),
            LayoutRect {
                x: 0,
                y: 0,
                width: 10,
                height: 10,
            },
        );
    }

    #[test]
    fn register_active_with_owner_succeeds() {
        let mut reg = HitboxRegistry::with_owner(ComponentOwner::Test);
        let id = HitboxId::new();
        reg.register_active(
            id,
            LayoutRect {
                x: 0,
                y: 0,
                width: 10,
                height: 10,
            },
        );
        assert_eq!(reg.len(), 1);
        let (hit_id, owner, _rect) = reg.hit_test(screen_pos(5, 5)).unwrap();
        assert_eq!(hit_id, id);
        assert_eq!(owner, ComponentOwner::Test);
    }

    #[test]
    fn overlay_entries_hit_before_standard() {
        let mut reg = HitboxRegistry::new();
        let standard_id = HitboxId::new();
        let overlay_id = HitboxId::new();
        let mut slotmap = slotmap::SlotMap::<OverlayKey, ()>::with_key();
        let overlay_key = slotmap.insert(());
        reg.register(
            standard_id,
            ComponentOwner::Test,
            LayoutRect {
                x: 0,
                y: 0,
                width: 20,
                height: 20,
            },
        );
        reg.register(
            overlay_id,
            ComponentOwner::Overlay(overlay_key),
            LayoutRect {
                x: 5,
                y: 5,
                width: 10,
                height: 10,
            },
        );
        let (hit_id, owner, _rect) = reg.hit_test(screen_pos(7, 7)).unwrap();
        assert_eq!(hit_id, overlay_id);
        assert!(matches!(owner, ComponentOwner::Overlay(_)));
    }

    #[test]
    fn swap_entries_exchanges_registries() {
        let mut a = HitboxRegistry::new();
        let mut b = HitboxRegistry::new();
        let id_a = HitboxId::new();
        let id_b = HitboxId::new();
        a.register(
            id_a,
            ComponentOwner::Test,
            LayoutRect {
                x: 0,
                y: 0,
                width: 5,
                height: 5,
            },
        );
        b.register(
            id_b,
            ComponentOwner::Test,
            LayoutRect {
                x: 10,
                y: 10,
                width: 5,
                height: 5,
            },
        );
        a.swap_entries(&mut b);
        assert!(a.hit_test(screen_pos(2, 2)).is_none());
        assert!(a.hit_test(screen_pos(12, 12)).is_some());
        assert!(b.hit_test(screen_pos(2, 2)).is_some());
        assert!(b.hit_test(screen_pos(12, 12)).is_none());
    }

    #[test]
    fn with_owner_sets_active_owner() {
        let reg = HitboxRegistry::with_owner(ComponentOwner::Test);
        assert!(reg.active_owner.is_some());
        assert_eq!(reg.active_owner.unwrap(), ComponentOwner::Test);
    }

    #[test]
    fn hit_test_all_returns_overlay_then_standard_in_order() {
        let mut reg = HitboxRegistry::new();
        reg.register(
            HitboxId::new(),
            ComponentOwner::Window(slotmap::DefaultKey::default()),
            LayoutRect {
                x: 0,
                y: 0,
                width: 10,
                height: 10,
            },
        );
        reg.register(
            HitboxId::new(),
            ComponentOwner::Overlay(OverlayKey::default()),
            LayoutRect {
                x: 0,
                y: 0,
                width: 10,
                height: 10,
            },
        );
        let results: Vec<_> = reg.hit_test_all(screen_pos(5, 5)).collect();
        assert_eq!(results.len(), 2);
        // Overlay entry should come first
        assert_eq!(results[0].1, ComponentOwner::Overlay(OverlayKey::default()));
        assert_eq!(
            results[1].1,
            ComponentOwner::Window(slotmap::DefaultKey::default())
        );
    }

    #[test]
    fn checkpoint_rollback_discards_entries_since_snapshot() {
        let mut reg = HitboxRegistry::new();
        reg.register(
            HitboxId::new(),
            ComponentOwner::Test,
            LayoutRect {
                x: 0,
                y: 0,
                width: 10,
                height: 10,
            },
        );
        let checkpoint = reg.checkpoint();
        reg.register(
            HitboxId::new(),
            ComponentOwner::Test,
            LayoutRect {
                x: 20,
                y: 0,
                width: 10,
                height: 10,
            },
        );
        assert_eq!(reg.len(), 2);
        reg.rollback(checkpoint);
        assert_eq!(reg.len(), 1);
        assert!(reg.hit_test(screen_pos(5, 5)).is_some());
        assert!(reg.hit_test(screen_pos(25, 5)).is_none());
    }

    #[test]
    fn hit_test_all_empty_returns_empty_iterator() {
        let reg = HitboxRegistry::new();
        let results: Vec<_> = reg.hit_test_all(screen_pos(5, 5)).collect();
        assert!(results.is_empty());
    }

    #[test]
    fn hit_test_all_only_returns_matching_position() {
        let mut reg = HitboxRegistry::new();
        reg.register(
            HitboxId::new(),
            ComponentOwner::Test,
            LayoutRect {
                x: 0,
                y: 0,
                width: 10,
                height: 10,
            },
        );
        reg.register(
            HitboxId::new(),
            ComponentOwner::Chrome(crate::chrome::ChromeTarget::EmptyStatePlaceholder),
            LayoutRect {
                x: 20,
                y: 20,
                width: 10,
                height: 10,
            },
        );
        let results: Vec<_> = reg.hit_test_all(screen_pos(5, 5)).collect();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].1, ComponentOwner::Test);
    }
}
