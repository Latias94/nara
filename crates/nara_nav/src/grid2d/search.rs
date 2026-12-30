use super::{GlobalGridCell, GridCell, GridNav2d, PartitionedGridPath2d};
use hodox_grid::{
    AreaMaskRule, ChunkedGrid, GridError, GridFilter, GridRule, GridScratch, PathStats,
    SearchOptions,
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

struct CardinalOnlyRule {
    area_mask: u32,
}
impl GridRule for CardinalOnlyRule {
    fn filter(&self) -> GridFilter {
        filter(self.area_mask)
    }
    fn extra_cost(&self, _: &ChunkedGrid, from: GlobalGridCell, to: GlobalGridCell) -> u64 {
        if from.x != to.x && from.y != to.y {
            u64::MAX
        } else {
            0
        }
    }
}

pub(super) fn filter(area_mask: u32) -> GridFilter {
    GridFilter {
        area_mask,
        footprint: 1,
    }
}

impl GridPathOptions {
    fn query<T>(self, run: impl FnOnce(&dyn GridRule, SearchOptions) -> T) -> T {
        let options = SearchOptions {
            max_expansions: self.max_expansions.saturating_add(1),
            smooth: self.smooth,
            ..Default::default()
        };
        if self.diagonal {
            run(&AreaMaskRule(filter(self.area_mask)), options)
        } else {
            run(
                &CardinalOnlyRule {
                    area_mask: self.area_mask,
                },
                options,
            )
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum Search {
    Astar,
    Jps,
}

impl Search {
    pub(super) fn path(
        self,
        grid: &ChunkedGrid,
        start: GlobalGridCell,
        goal: GlobalGridCell,
        options: GridPathOptions,
    ) -> Option<PartitionedGridPath2d> {
        let find = match self {
            Self::Astar => ChunkedGrid::find_path_astar,
            Self::Jps => ChunkedGrid::find_path_jps,
        };
        // Size for short local paths first. A distant resident region must not
        // force the allocation of its entire search space on every query.
        let mut capacity = 256;
        let path = options.query(|rule, opts| {
            loop {
                let mut scratch = GridScratch::with_capacity(capacity);
                match find(grid, start, goal, rule, opts, &mut scratch) {
                    Err(GridError::ScratchTooSmall) => capacity *= 2,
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
        search: Search,
    ) -> Option<GridPath2d> {
        if !self.layout.contains(start) || !self.layout.contains(goal) {
            return None;
        }
        let path = search.path(&self.grid, start.graph(), goal.graph(), options)?;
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
        search: Search,
    ) -> Result<Option<PathStats>, GridError> {
        out.clear();
        if !self.layout.contains(start) || !self.layout.contains(goal) {
            return Ok(None);
        }
        let find = match search {
            Search::Astar => ChunkedGrid::find_path_astar_into,
            Search::Jps => ChunkedGrid::find_path_jps_into,
        };
        // Vec's in-place collect reuses the allocation for equal-sized, equally
        // aligned cells on the pinned toolchain. Gate B measures both conversions.
        let mut cells = std::mem::take(out)
            .into_iter()
            .map(GridCell::graph)
            .collect();
        let result = options.query(|rule, opts| {
            find(
                &self.grid,
                start.graph(),
                goal.graph(),
                rule,
                opts,
                scratch,
                &mut cells,
            )
        });
        if result.is_err() {
            cells.clear();
        }
        *out = cells.into_iter().map(GridCell::local).collect();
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
