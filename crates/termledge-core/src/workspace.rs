use crate::model::LayoutMode;

pub type PaneId = u64;
pub type DividerId = u64;

pub const MAX_PANES_PER_TAB: usize = 16;
const MIN_PANE_W: f32 = 160.0;
const MIN_PANE_H: f32 = 96.0;

#[derive(Debug, Clone)]
pub enum SplitNode {
    Leaf(PaneId),
    Split {
        divider_id: DividerId,
        /// `true` = left/right vertical divider; `false` = top/bottom horizontal divider.
        vertical: bool,
        ratio: f32,
        first: Box<SplitNode>,
        second: Box<SplitNode>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PaneRect {
    pub pane_id: PaneId,
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DividerRect {
    pub divider_id: DividerId,
    pub vertical: bool,
    pub x: f32,
    pub y: f32,
    pub span: f32,
    pub axis_origin: f32,
    pub axis_extent: f32,
}

#[derive(Debug, Clone)]
pub struct SplitTree {
    root: SplitNode,
    next_divider_id: DividerId,
}

impl SplitTree {
    pub fn single(pane_id: PaneId) -> Self {
        Self {
            root: SplitNode::Leaf(pane_id),
            next_divider_id: 1,
        }
    }

    pub fn pane_count(&self) -> usize {
        count_leaves(&self.root)
    }

    pub fn pane_ids(&self) -> Vec<PaneId> {
        let mut ids = Vec::new();
        collect_leaves(&self.root, &mut ids);
        ids
    }

    pub fn can_split(&self, target: PaneId, vertical: bool, area_w: f32, area_h: f32, mode: LayoutMode) -> bool {
        if self.pane_count() >= MAX_PANES_PER_TAB {
            return false;
        }
        let (panes, _) = self.solve(area_w, area_h, 1.0, mode);
        let Some(rect) = panes.iter().find(|p| p.pane_id == target) else {
            return false;
        };
        let gap = gap_for(mode);
        if vertical {
            (rect.width - gap) * 0.5 >= MIN_PANE_W
        } else {
            (rect.height - gap) * 0.5 >= MIN_PANE_H
        }
    }

    pub fn split_pane(&mut self, target: PaneId, new_pane: PaneId, vertical: bool) -> bool {
        if self.pane_count() >= MAX_PANES_PER_TAB {
            return false;
        }
        let divider_id = self.next_divider_id;
        if split_node(&mut self.root, target, new_pane, divider_id, vertical) {
            self.next_divider_id += 1;
            true
        } else {
            false
        }
    }

    /// Removes `target` from the tree. Returns `None` if it was the only pane left.
    pub fn close_pane(&mut self, target: PaneId) -> Option<PaneId> {
        if self.pane_count() <= 1 {
            return None;
        }
        if remove_leaf(&mut self.root, target) {
            self.pane_ids().first().copied()
        } else {
            None
        }
    }

    pub fn set_divider_ratio(&mut self, divider_id: DividerId, ratio: f32) -> bool {
        let clamped = ratio.clamp(0.15, 0.85);
        update_ratio(&mut self.root, divider_id, clamped)
    }

    pub fn reset_divider(&mut self, divider_id: DividerId) -> bool {
        update_ratio(&mut self.root, divider_id, 0.5)
    }

    /// Computes flat, physical-pixel-snapped pane and divider rectangles for Slint.
    pub fn solve(
        &self,
        width: f32,
        height: f32,
        scale_factor: f32,
        mode: LayoutMode,
    ) -> (Vec<PaneRect>, Vec<DividerRect>) {
        let scale = scale_factor.max(1.0);
        let gap = gap_for(mode);
        let mut panes = Vec::new();
        let mut dividers = Vec::new();
        solve_node(
            &self.root,
            0.0,
            0.0,
            width.max(0.0),
            height.max(0.0),
            gap,
            scale,
            &mut panes,
            &mut dividers,
        );
        (panes, dividers)
    }
}

fn gap_for(mode: LayoutMode) -> f32 {
    match mode {
        LayoutMode::Flush => 1.0,
        LayoutMode::Islands => 8.0,
    }
}

fn snap(val: f32, scale: f32) -> f32 {
    (val * scale).round() / scale
}

fn count_leaves(node: &SplitNode) -> usize {
    match node {
        SplitNode::Leaf(_) => 1,
        SplitNode::Split { first, second, .. } => count_leaves(first) + count_leaves(second),
    }
}

fn collect_leaves(node: &SplitNode, out: &mut Vec<PaneId>) {
    match node {
        SplitNode::Leaf(id) => out.push(*id),
        SplitNode::Split { first, second, .. } => {
            collect_leaves(first, out);
            collect_leaves(second, out);
        }
    }
}

fn split_node(
    node: &mut SplitNode,
    target: PaneId,
    new_pane: PaneId,
    divider_id: DividerId,
    vertical: bool,
) -> bool {
    match node {
        SplitNode::Leaf(id) if *id == target => {
            let old = *id;
            *node = SplitNode::Split {
                divider_id,
                vertical,
                ratio: 0.5,
                first: Box::new(SplitNode::Leaf(old)),
                second: Box::new(SplitNode::Leaf(new_pane)),
            };
            true
        }
        SplitNode::Leaf(_) => false,
        SplitNode::Split { first, second, .. } => {
            split_node(first, target, new_pane, divider_id, vertical)
                || split_node(second, target, new_pane, divider_id, vertical)
        }
    }
}

fn remove_leaf(node: &mut SplitNode, target: PaneId) -> bool {
    let replacement = match node {
        SplitNode::Leaf(_) => return false,
        SplitNode::Split { first, second, .. } => {
            if matches!(first.as_ref(), SplitNode::Leaf(id) if *id == target) {
                Some((**second).clone())
            } else if matches!(second.as_ref(), SplitNode::Leaf(id) if *id == target) {
                Some((**first).clone())
            } else {
                return remove_leaf(first, target) || remove_leaf(second, target);
            }
        }
    };
    if let Some(next) = replacement {
        *node = next;
        true
    } else {
        false
    }
}

fn update_ratio(node: &mut SplitNode, target_id: DividerId, ratio: f32) -> bool {
    match node {
        SplitNode::Leaf(_) => false,
        SplitNode::Split {
            divider_id,
            ratio: r,
            first,
            second,
            ..
        } => {
            if *divider_id == target_id {
                *r = ratio;
                true
            } else {
                update_ratio(first, target_id, ratio) || update_ratio(second, target_id, ratio)
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn solve_node(
    node: &SplitNode,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    gap: f32,
    scale: f32,
    panes: &mut Vec<PaneRect>,
    dividers: &mut Vec<DividerRect>,
) {
    match node {
        SplitNode::Leaf(pane_id) => {
            let x0 = snap(x, scale);
            let y0 = snap(y, scale);
            let x1 = snap(x + w, scale);
            let y1 = snap(y + h, scale);
            panes.push(PaneRect {
                pane_id: *pane_id,
                x: x0,
                y: y0,
                width: (x1 - x0).max(0.0),
                height: (y1 - y0).max(0.0),
            });
        }
        SplitNode::Split {
            divider_id,
            vertical,
            ratio,
            first,
            second,
        } => {
            if *vertical {
                let avail = (w - gap).max(0.0);
                let w1 = snap(avail * *ratio, scale);
                let w2 = (avail - w1).max(0.0);
                let div_x = snap(x + w1 + gap * 0.5, scale);
                dividers.push(DividerRect {
                    divider_id: *divider_id,
                    vertical: true,
                    x: div_x,
                    y: snap(y, scale),
                    span: snap(h, scale),
                    axis_origin: x,
                    axis_extent: avail,
                });
                solve_node(first, x, y, w1, h, gap, scale, panes, dividers);
                solve_node(second, x + w1 + gap, y, w2, h, gap, scale, panes, dividers);
            } else {
                let avail = (h - gap).max(0.0);
                let h1 = snap(avail * *ratio, scale);
                let h2 = (avail - h1).max(0.0);
                let div_y = snap(y + h1 + gap * 0.5, scale);
                dividers.push(DividerRect {
                    divider_id: *divider_id,
                    vertical: false,
                    x: snap(x, scale),
                    y: div_y,
                    span: snap(w, scale),
                    axis_origin: y,
                    axis_extent: avail,
                });
                solve_node(first, x, y, w, h1, gap, scale, panes, dividers);
                solve_node(second, x, y + h1 + gap, w, h2, gap, scale, panes, dividers);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_and_solve_flush_and_islands() {
        let mut tree = SplitTree::single(1);
        assert!(tree.split_pane(1, 2, true));
        assert!(tree.split_pane(2, 3, false));
        assert_eq!(tree.pane_count(), 3);

        let (panes, divs) = tree.solve(1001.0, 601.0, 2.0, LayoutMode::Flush);
        assert_eq!(panes.len(), 3);
        assert_eq!(divs.len(), 2);
        assert_eq!(panes[0].width, 500.0);
        assert_eq!(panes[1].x, 501.0);
        assert_eq!(panes[1].height, 300.0);
        assert_eq!(panes[2].y, 301.0);

        let (island_panes, island_divs) = tree.solve(1008.0, 608.0, 2.0, LayoutMode::Islands);
        assert_eq!(island_panes[0].width, 500.0);
        assert_eq!(island_panes[1].x, 508.0);
        assert_eq!(island_panes[2].y, 308.0);
        let expected_div_x = (island_panes[0].x + island_panes[0].width + island_panes[1].x) * 0.5;
        assert!((island_divs[0].x - expected_div_x).abs() <= 0.5);
        let expected_div_y = (island_panes[1].y + island_panes[1].height + island_panes[2].y) * 0.5;
        assert!((island_divs[1].y - expected_div_y).abs() <= 0.5);

        assert_eq!(tree.close_pane(2), Some(1));
        assert_eq!(tree.pane_count(), 2);
    }
}
