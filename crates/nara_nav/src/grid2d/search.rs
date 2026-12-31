use super::{GlobalGridCell, GridCell, GridNav2d, PartitionedGridPath2d};
use hodox_grid::{
    CellAccess, ChunkedGrid, GridError, GridFilter, GridRule, GridScratch, GridTopology, PathStats,
    SearchOptions,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GridPathOptions {
    /// Disable diagonals on Square8 with a shared Square4 view. After a write
    /// the first such query builds a page directory, even with caller buffers.
    pub diagonal: bool,
    /// Square side in cells (1..=8). Zero means one. Hexes support one cell.
    pub footprint: u8,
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
            footprint: 1,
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

// A surcharge cannot reproduce Square4's Manhattan heuristic and expansion budget.
// Build the shared-page directory on the first cardinal query after a write.
pub(super) fn search_grid<'a>(
    grid: &'a ChunkedGrid,
    cache: &'a std::sync::OnceLock<ChunkedGrid>,
    options: GridPathOptions,
) -> &'a ChunkedGrid {
    if options.diagonal || !matches!(grid.topology(), GridTopology::Square8 { .. }) {
        return grid;
    }
    cache.get_or_init(|| cardinal_view(grid))
}
pub(super) fn cardinal_view(grid: &ChunkedGrid) -> ChunkedGrid {
    let mut view = ChunkedGrid::new(GridTopology::Square4, grid.chunk_size()).expect("valid side");
    for (&key, page) in grid.resident_chunks() {
        view.mount_chunk(key, page.clone())
            .expect("same page geometry");
    }
    view
}

pub(super) fn filter(area_mask: u32) -> GridFilter {
    GridFilter {
        area_mask,
        footprint: 1,
    }
}

impl GridPathOptions {
    fn options(self) -> SearchOptions {
        SearchOptions {
            max_expansions: self.max_expansions.saturating_add(1),
            smooth: self.smooth,
            ..Default::default()
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum Search<'a> {
    Astar,
    Rule(&'a dyn GridRule),
    Jps,
}

struct PathRule<'a>(GridPathOptions, Search<'a>);
impl GridRule for PathRule<'_> {
    fn filter(&self) -> GridFilter {
        let mut f = match self.1 {
            Search::Rule(rule) => rule.filter(),
            _ => GridFilter::default(),
        };
        f.area_mask &= self.0.area_mask;
        f.footprint = f.footprint.max(self.0.footprint).max(1);
        f
    }
    fn access(&self, grid: &ChunkedGrid, c: GlobalGridCell) -> CellAccess {
        match self.1 {
            Search::Rule(rule) => rule.access(grid, c),
            _ => CellAccess::Passable,
        }
    }
    fn extra_cost(&self, grid: &ChunkedGrid, a: GlobalGridCell, b: GlobalGridCell) -> u64 {
        match self.1 {
            Search::Rule(rule) => rule.extra_cost(grid, a, b),
            _ => 0,
        }
    }
    fn is_uniform_default(&self) -> bool {
        !matches!(self.1, Search::Rule(_))
    }
}

const RETAINED_NODES: usize = 4096;
thread_local! {
    static WORK: std::cell::RefCell<(usize, GridScratch)> = std::cell::RefCell::new((256, GridScratch::with_capacity(256)));
}

impl Search<'_> {
    pub(super) fn path(
        self,
        grid: &ChunkedGrid,
        start: GlobalGridCell,
        goal: GlobalGridCell,
        options: GridPathOptions,
    ) -> Option<PartitionedGridPath2d> {
        if options.max_expansions == 0 && start != goal {
            return None;
        }
        let find = match self {
            Self::Astar | Self::Rule(_) => ChunkedGrid::find_path_astar,
            Self::Jps => ChunkedGrid::find_path_jps,
        };
        // Size for short local paths first. A distant resident region must not
        // force the allocation of its entire search space on every query.
        let rule = PathRule(options, self);
        let path = WORK.with_borrow_mut(|(capacity, scratch)| {
            let mut temporary;
            let mut active = &mut *scratch;
            let mut size = *capacity;
            loop {
                match find(grid, start, goal, &rule, options.options(), active) {
                    Err(GridError::ScratchTooSmall) => {
                        size = size.checked_mul(2)?;
                        if size <= RETAINED_NODES {
                            *capacity = size;
                            *scratch = GridScratch::with_capacity(size);
                            active = scratch;
                        } else {
                            temporary = GridScratch::with_capacity(size);
                            active = &mut temporary;
                        }
                    }
                    result => break result.ok().flatten(),
                }
            }
        })?;
        Some(PartitionedGridPath2d {
            cells: path.cells,
            total_cost: path.total_cost,
            expansions: path.expansions.saturating_sub(1),
        })
    }
}

impl GridNav2d {
    fn search_grid(&self, options: GridPathOptions) -> &ChunkedGrid {
        search_grid(&self.grid, &self.cardinal, options)
    }
    /// Intersect area masks and use the larger of the two footprints.
    pub fn find_path_astar_with_rule(
        &self,
        start: GridCell,
        goal: GridCell,
        options: GridPathOptions,
        rule: &dyn GridRule,
    ) -> Option<GridPath2d> {
        self.path(start, goal, options, Search::Rule(rule))
    }
    pub fn find_path_astar_with_rule_into(
        &self,
        start: GridCell,
        goal: GridCell,
        options: GridPathOptions,
        rule: &dyn GridRule,
        scratch: &mut GridScratch,
        out: &mut Vec<GridCell>,
    ) -> Result<Option<PathStats>, GridError> {
        self.path_into(start, goal, options, scratch, out, Search::Rule(rule))
    }
    pub fn find_path_astar(
        &self,
        start: GridCell,
        goal: GridCell,
        options: GridPathOptions,
    ) -> Option<GridPath2d> {
        self.path(start, goal, options, Search::Astar)
    }
    pub fn find_path_jps(
        &self,
        start: GridCell,
        goal: GridCell,
        options: GridPathOptions,
    ) -> Option<GridPath2d> {
        self.path(start, goal, options, Search::Jps)
    }
    fn path(
        &self,
        start: GridCell,
        goal: GridCell,
        options: GridPathOptions,
        search: Search<'_>,
    ) -> Option<GridPath2d> {
        if !self.layout.contains(start) || !self.layout.contains(goal) {
            return None;
        }
        let path = search.path(
            self.search_grid(options),
            start.graph(),
            goal.graph(),
            options,
        )?;
        Some(GridPath2d {
            cells: path.cells.into_iter().map(GridCell::local).collect(),
            total_cost: path.total_cost,
            expansions: path.expansions,
        })
    }

    /// Fixed storage. Expansions exclude the goal. Insufficient storage and
    /// exhausted budgets are reported separately from an unreachable goal.
    pub fn find_path_astar_into(
        &self,
        start: GridCell,
        goal: GridCell,
        options: GridPathOptions,
        scratch: &mut GridScratch,
        out: &mut Vec<GridCell>,
    ) -> Result<Option<PathStats>, GridError> {
        self.path_into(start, goal, options, scratch, out, Search::Astar)
    }
    /// Same buffer and budget contract as [`Self::find_path_astar_into`].
    pub fn find_path_jps_into(
        &self,
        start: GridCell,
        goal: GridCell,
        options: GridPathOptions,
        scratch: &mut GridScratch,
        out: &mut Vec<GridCell>,
    ) -> Result<Option<PathStats>, GridError> {
        self.path_into(start, goal, options, scratch, out, Search::Jps)
    }
    fn path_into(
        &self,
        start: GridCell,
        goal: GridCell,
        options: GridPathOptions,
        scratch: &mut GridScratch,
        out: &mut Vec<GridCell>,
        search: Search<'_>,
    ) -> Result<Option<PathStats>, GridError> {
        out.clear();
        if !self.layout.contains(start) || !self.layout.contains(goal) {
            if options.max_expansions == 0 {
                return Err(GridError::InvalidBudget);
            }
            return Ok(None);
        }
        // Vec's in-place collect reuses the allocation for equal-sized, equally
        // aligned cells on the pinned toolchain. Gate B measures both conversions.
        let mut cells = std::mem::take(out)
            .into_iter()
            .map(GridCell::graph)
            .collect();
        let result = search.path_into(
            self.search_grid(options),
            start.graph(),
            goal.graph(),
            options,
            scratch,
            &mut cells,
        );
        *out = cells.into_iter().map(GridCell::local).collect();
        result
    }
}
impl Search<'_> {
    pub(super) fn path_into(
        self,
        grid: &ChunkedGrid,
        start: GlobalGridCell,
        goal: GlobalGridCell,
        options: GridPathOptions,
        scratch: &mut GridScratch,
        out: &mut Vec<GlobalGridCell>,
    ) -> Result<Option<PathStats>, GridError> {
        out.clear();
        if options.max_expansions == 0 && start != goal {
            return Err(GridError::InvalidBudget);
        }
        let find = match self {
            Self::Astar | Self::Rule(_) => ChunkedGrid::find_path_astar_into,
            Self::Jps => ChunkedGrid::find_path_jps_into,
        };
        let result = find(
            grid,
            start,
            goal,
            &PathRule(options, self),
            options.options(),
            scratch,
            out,
        );
        if options.max_expansions == 0 && matches!(result, Ok(None)) {
            return Err(GridError::InvalidBudget);
        }
        if result.is_err() {
            out.clear();
        }
        Ok(result?.map(|mut stats| {
            stats.expansions = stats.expansions.saturating_sub(1);
            stats
        }))
    }
}

#[test]
fn short_search_on_large_grid_obeys_expansion_budget() {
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
    }
}

#[test]
fn large_search_releases_peak_scratch_and_keeps_caller_storage() {
    let grid = GridNav2d::new(8192, 1, 1., glam::Vec2::ZERO).unwrap();
    let start = GridCell::new(0, 0);
    let goal = GridCell::new(8191, 0);
    let options = GridPathOptions::default();
    let path = grid.find_path_astar(start, goal, options).unwrap();
    assert!(path.expansions > RETAINED_NODES);
    WORK.with_borrow(|(capacity, _)| assert!(*capacity <= RETAINED_NODES));
    let mut scratch = GridScratch::with_capacity(16384);
    let mut cells = Vec::with_capacity(16384);
    grid.find_path_astar_into(start, goal, options, &mut scratch, &mut cells)
        .unwrap()
        .unwrap();
    assert_eq!(cells, path.cells);
    assert_eq!(scratch.capacity(), 16384);
}
