use super::{
    BinaryHeap, DEFAULT_COST, DIRECTIONS, GridCell, GridNav2d, IVec2, Layout, Reverse, diagonal,
    step_cost,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GridPathOptions {
    pub diagonal: bool,
    pub area_mask: u32,
    /// Maximum number of non-goal nodes taken from the frontier for expansion.
    pub max_expansions: usize,
    /// Keep only endpoints and turns, preserving the traversed cells and cost.
    pub smooth: bool,
}

impl Default for GridPathOptions {
    fn default() -> Self {
        Self {
            diagonal: true,
            area_mask: u32::MAX,
            max_expansions: usize::MAX,
            smooth: false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GridPath2d {
    /// Includes both endpoints, or a single cell when start equals goal.
    pub cells: Vec<GridCell>,
    pub total_cost: u64,
    pub expansions: usize,
}

#[derive(Default)]
struct SearchBuffers {
    costs: Vec<u64>,
    parents: Vec<usize>,
    touched: Vec<usize>,
    queue: BinaryHeap<Reverse<(u64, u64, usize)>>,
}
impl super::SearchStorage for SearchBuffers {
    fn reserved_bytes(&self) -> usize {
        self.costs.capacity() * size_of::<u64>()
            + (self.parents.capacity() + self.touched.capacity()) * size_of::<usize>()
            + self.queue.capacity() * size_of::<Reverse<(u64, u64, usize)>>()
    }
}
thread_local! { static SEARCH: std::cell::RefCell<SearchBuffers> = Default::default(); }

impl GridNav2d {
    pub fn find_path_astar(
        &self,
        start: GridCell,
        goal: GridCell,
        options: GridPathOptions,
    ) -> Option<GridPath2d> {
        self.search(start, goal, options, false)
    }

    /// Jump Point Search for uniform 8-way terrain. Mixed costs and cardinal
    /// movement use the same A* frontier with single-cell neighbors.
    pub fn find_path_jps(
        &self,
        start: GridCell,
        goal: GridCell,
        options: GridPathOptions,
    ) -> Option<GridPath2d> {
        self.search(start, goal, options, true)
    }

    fn search(
        &self,
        start: GridCell,
        goal: GridCell,
        options: GridPathOptions,
        jumps: bool,
    ) -> Option<GridPath2d> {
        let mask = options.area_mask;
        if !self.is_walkable(start, mask) || !self.is_walkable(goal, mask) {
            return None;
        }
        let start_index = self.layout.index(start)?;
        let (minimum, maximum) = if self.custom_costs == 0 {
            (DEFAULT_COST, DEFAULT_COST)
        } else {
            self.cost_range(mask)?
        };
        let jumps = jumps && options.diagonal && minimum == maximum;
        let heuristic = |cell: GridCell| distance(cell, goal, minimum, options.diagonal);
        SEARCH.with_borrow_mut(|slot| {
            let guard = super::SearchGuard(slot);
            let SearchBuffers {
                costs,
                parents,
                touched,
                queue,
            } = &mut *guard.0;
            // Only clear visited cells, including after early returns and budget exits.
            for index in touched.drain(..) {
                costs[index] = u64::MAX;
            }
            if costs.len() < self.cells.len() {
                costs.resize(self.cells.len(), u64::MAX);
                parents.resize(self.cells.len(), 0);
            }
            touched.push(start_index);
            costs[start_index] = 0;
            parents[start_index] = start_index;
            queue.clear();
            queue.push(Reverse((heuristic(start), heuristic(start), start_index)));
            let mut expansions = 0;
            while let Some(Reverse((estimate, remaining, index))) = queue.pop() {
                let cost = estimate - remaining;
                if costs[index] != cost {
                    continue;
                }
                let cell = self.layout.cell(index);
                if cell == goal {
                    return Some(GridPath2d {
                        cells: trace(self.layout, parents, index, options.smooth),
                        total_cost: cost,
                        expansions,
                    });
                }
                if expansions == options.max_expansions {
                    return None;
                }
                expansions += 1;
                let incoming = self.layout.cell(parents[index]).direction_to(cell);
                for dir in DIRECTIONS {
                    if !options.diagonal && diagonal(dir) {
                        continue;
                    }
                    let next = if jumps {
                        if !self.successor(cell, incoming, dir, mask) {
                            continue;
                        }
                        self.jump(cell, dir, goal, mask)
                    } else {
                        self.step(cell, dir, mask)
                    };
                    let Some(next) = next else { continue };
                    let target = self.layout.index(next)?;
                    let candidate =
                        cost + distance(cell, next, self.cells[target].cost, options.diagonal);
                    if candidate < costs[target] {
                        if costs[target] == u64::MAX {
                            touched.push(target);
                        }
                        costs[target] = candidate;
                        parents[target] = index;
                        let h = heuristic(next);
                        queue.push(Reverse((candidate + h, h, target)));
                    }
                }
            }
            None
        })
    }

    // With corner cutting forbidden, a side turn is forced when the same
    // side was blocked one cell earlier. Its forward diagonal is also a successor.
    fn forced_side(&self, cell: GridCell, forward: IVec2, side: IVec2, mask: u32) -> bool {
        self.is_walkable(cell.offset(side), mask)
            && !self.is_walkable(cell.offset(side - forward), mask)
    }

    fn successor(&self, cell: GridCell, incoming: IVec2, dir: IVec2, mask: u32) -> bool {
        if incoming == IVec2::ZERO || incoming == dir {
            return true;
        }
        if diagonal(incoming) {
            return dir == IVec2::new(incoming.x, 0) || dir == IVec2::new(0, incoming.y);
        }
        if incoming.dot(dir) < 0 {
            return false;
        }
        let side = if diagonal(dir) { dir - incoming } else { dir };
        self.forced_side(cell, incoming, side, mask)
    }

    fn jump(&self, mut cell: GridCell, dir: IVec2, goal: GridCell, mask: u32) -> Option<GridCell> {
        while let Some(next) = self.step(cell, dir, mask) {
            cell = next;
            if cell == goal {
                return Some(cell);
            }
            if diagonal(dir) {
                // Only diagonal rays launch sub-rays, bounding recursion to one level.
                if self.jump(cell, IVec2::new(dir.x, 0), goal, mask).is_some()
                    || self.jump(cell, IVec2::new(0, dir.y), goal, mask).is_some()
                {
                    return Some(cell);
                }
            } else {
                let side = IVec2::new(dir.y, dir.x);
                if self.forced_side(cell, dir, side, mask)
                    || self.forced_side(cell, dir, -side, mask)
                {
                    return Some(cell);
                }
            }
        }
        None
    }
}

fn distance(from: GridCell, to: GridCell, cost: u16, diagonal: bool) -> u64 {
    let dx = u64::from(from.x.abs_diff(to.x));
    let dy = u64::from(from.y.abs_diff(to.y));
    let diagonals = if diagonal { dx.min(dy) } else { 0 };
    (dx + dy - 2 * diagonals) * u64::from(cost) + diagonals * step_cost(cost, true)
}

fn trace(layout: Layout, parents: &[usize], mut index: usize, smooth: bool) -> Vec<GridCell> {
    let mut cell = layout.cell(index);
    let mut cells = vec![cell];
    let mut previous = IVec2::ZERO;
    while parents[index] != index {
        index = parents[index];
        let parent = layout.cell(index);
        let dir = cell.direction_to(parent);
        if smooth {
            if previous == dir {
                cells.pop();
            }
            cells.push(parent);
            cell = parent;
        } else {
            while cell != parent {
                cell = cell.offset(dir);
                cells.push(cell);
            }
        }
        previous = dir;
    }
    cells.reverse();
    cells
}

#[test]
fn oversized_workspace_released_on_success_and_budget_exit() {
    use super::SearchStorage;
    let grid = GridNav2d::new(512, 512, 1., glam::Vec2::ZERO).unwrap();
    for max_expansions in [1, 0] {
        let path = grid.find_path_astar(
            GridCell::new(0, 0),
            GridCell::new(1, 0),
            GridPathOptions {
                max_expansions,
                ..Default::default()
            },
        );
        assert_eq!(path.is_some(), max_expansions == 1);
        SEARCH.with_borrow(|b| assert_eq!(b.reserved_bytes(), 0));
    }
}
