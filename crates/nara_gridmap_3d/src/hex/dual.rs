use crate::GridOrientation;

/// Sorted representatives of the multisets of three ternary heights, excluding
/// air and cliff interior. Burnside gives (27 + 2 * 3 + 3 * 9) / 6 = 10.
pub const HEX_DUAL_TILES: [[u8; 3]; 8] = [
    [0, 0, 1],
    [0, 0, 2],
    [0, 1, 1],
    [0, 1, 2],
    [0, 2, 2],
    [1, 1, 1],
    [1, 1, 2],
    [1, 2, 2],
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HexDualTileLookup {
    pub canonical_id: u8,
    orientation_code: u8,
}
impl HexDualTileLookup {
    /// Canonical to observed, about the junction center. In the tile frame c0
    /// lies on +Z and c1, c2 follow by positive 120-degree yaw. MirrorX fixes c0.
    pub fn orientation(self) -> GridOrientation {
        GridOrientation::from_raw_hex(self.orientation_code).expect("D3 is a subgroup of D6")
    }
}

/// Indexed by c0 + 3*c1 + 9*c2. Visit rotations first so only the all-distinct
/// tile needs reflected placements.
pub const HEX_DUAL_GRID_25D_LUT: [Option<HexDualTileLookup>; 27] = {
    let mut table = [None; 27];
    let mut id = 0;
    while id < HEX_DUAL_TILES.len() {
        let mut op = 0;
        while op < 6 {
            let mut index = 0;
            let mut i = 0;
            while i < 3 {
                let j = (op + if op < 3 { i } else { 3 - i }) % 3;
                index += HEX_DUAL_TILES[id][i] as usize * [1, 3, 9][j];
                i += 1;
            }
            if table[index].is_none() {
                table[index] = Some(HexDualTileLookup {
                    canonical_id: id as u8,
                    orientation_code: (op % 3 * 2) as u8 | if op >= 3 { 32 } else { 0 },
                });
            }
            op += 1;
        }
        id += 1;
    }
    table
};

/// Heights are 0 (empty), 1 (terrace), or 2 (cliff). Invalid heights and
/// interior junctions have no tile.
pub const fn resolve_hex_dual_junction([a, b, c]: [u8; 3]) -> Option<HexDualTileLookup> {
    if a > 2 || b > 2 || c > 2 {
        return None;
    }
    HEX_DUAL_GRID_25D_LUT[(a + 3 * b + 9 * c) as usize]
}
