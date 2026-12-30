use crate::{CaptureAovKind, CaptureError, ContactSheetManifest, ContactSheetTile};

pub struct ContactSheetTileInput<'a> {
    pub camera_name: &'a str,
    pub aov: CaptureAovKind,
    pub width: u32,
    pub height: u32,
    pub rgba: &'a [u8],
}
#[derive(Debug)]
pub struct ComposedContactSheet {
    pub manifest: ContactSheetManifest,
    pub rgba: Vec<u8>,
    pub png: Vec<u8>,
}

pub(crate) const BORDER: u32 = 2;
pub(crate) const HEADER: u32 = 13;
const INVALID: CaptureError =
    CaptureError::Invalid("invalid contact sheet dimensions or RGBA length");

/// Tile rectangles refer to the original pixels, excluding headers and gutters.
pub fn compose_contact_sheet(
    tiles: &[ContactSheetTileInput<'_>],
    max_columns: u32,
) -> Result<ComposedContactSheet, CaptureError> {
    let count = u32::try_from(tiles.len()).map_err(|_| INVALID)?;
    let columns = count.min(max_columns);
    if columns == 0 {
        return Err(INVALID);
    }
    let rows = count.div_ceil(columns);
    let mut cell_w = 0;
    let mut cell_h = 0;
    let mut labels = Vec::with_capacity(tiles.len());
    for t in tiles {
        if t.width == 0
            || t.height == 0
            || (t.width as u64 * t.height as u64).checked_mul(4) != Some(t.rgba.len() as u64)
        {
            return Err(INVALID);
        }
        let label = format!("{} | {:?}", t.camera_name, t.aov);
        let text_w = u32::try_from(label.chars().count())
            .ok()
            .and_then(|n| n.checked_mul(6))
            .and_then(|n| n.checked_add(6))
            .ok_or(INVALID)?;
        cell_w = cell_w.max(t.width).max(text_w);
        cell_h = cell_h.max(t.height);
        labels.push(label);
    }
    let dim = |size: u32, n: u32, extra: u32| {
        size.checked_add(extra + BORDER)
            .and_then(|s| s.checked_mul(n))
            .and_then(|s| s.checked_add(BORDER))
            .ok_or(INVALID)
    };
    let width = dim(cell_w, columns, 0)?;
    let height = dim(cell_h, rows, HEADER)?;
    let pixels = width as u64 * height as u64;
    if pixels > 128 * 1024 * 1024 {
        return Err(INVALID);
    }
    let mut rgba = [12, 16, 22, 255].repeat(pixels as usize);
    let mut manifest = ContactSheetManifest {
        width,
        height,
        columns,
        rows,
        tiles: Vec::with_capacity(tiles.len()),
    };
    let at = |x, y| ((y * width + x) * 4) as usize;
    for (i, (tile, label)) in tiles.iter().zip(labels).enumerate() {
        let x = BORDER + i as u32 % columns * (cell_w + BORDER);
        let top = BORDER + i as u32 / columns * (cell_h + BORDER + HEADER);
        let y = top + HEADER;
        for row in top..y {
            for pixel in rgba[at(x, row)..at(x + cell_w, row)].as_chunks_mut::<4>().0 {
                pixel.copy_from_slice(&[34, 44, 58, 255]);
            }
        }
        for (j, c) in label.chars().enumerate() {
            for (dx, bits) in glyph(c).iter().enumerate() {
                for dy in 0..7 {
                    if bits & (1 << dy) != 0 {
                        let p = at(x + 3 + j as u32 * 6 + dx as u32, top + 3 + dy);
                        rgba[p..p + 4].copy_from_slice(&[227, 239, 250, 255]);
                    }
                }
            }
        }
        for (row, src) in tile.rgba.chunks_exact(tile.width as usize * 4).enumerate() {
            let start = at(x, y + row as u32);
            let row = &mut rgba[start..start + src.len()];
            for (dst, pixel) in row
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(src.as_chunks::<4>().0)
            {
                let alpha = u16::from(pixel[3]);
                if alpha == 255 {
                    *dst = *pixel;
                } else {
                    for (bg, &fg) in dst[..3].iter_mut().zip(pixel) {
                        *bg = ((u16::from(fg) * alpha + u16::from(*bg) * (255 - alpha) + 127) / 255)
                            as u8;
                    }
                }
            }
        }
        manifest.tiles.push(ContactSheetTile {
            label,
            camera_name: tile.camera_name.into(),
            aov: tile.aov,
            x,
            y,
            width: tile.width,
            height: tile.height,
        });
    }
    let png = nara_render_host::png::encode_rgba8_png(width, height, &rgba)
        .map_err(|e| CaptureError::Setup(e.to_string()))?;
    Ok(ComposedContactSheet {
        manifest,
        rgba,
        png,
    })
}

// One column per byte, least significant bit at the top.
fn glyph(c: char) -> [u8; 5] {
    match c.to_ascii_uppercase() {
        'A' => [126, 9, 9, 9, 126],
        'B' => [127, 73, 73, 73, 54],
        'C' => [62, 65, 65, 65, 34],
        'D' => [127, 65, 65, 34, 28],
        'E' => [127, 73, 73, 73, 65],
        'F' => [127, 9, 9, 9, 1],
        'G' => [62, 65, 73, 73, 122],
        'H' => [127, 8, 8, 8, 127],
        'I' => [0, 65, 127, 65, 0],
        'J' => [32, 64, 65, 63, 1],
        'K' => [127, 8, 20, 34, 65],
        'L' => [127, 64, 64, 64, 64],
        'M' => [127, 2, 12, 2, 127],
        'N' => [127, 4, 8, 16, 127],
        'O' => [62, 65, 65, 65, 62],
        'P' => [127, 9, 9, 9, 6],
        'Q' => [62, 65, 81, 33, 94],
        'R' => [127, 9, 25, 41, 70],
        'S' => [38, 73, 73, 73, 50],
        'T' => [1, 1, 127, 1, 1],
        'U' => [63, 64, 64, 64, 63],
        'V' => [31, 32, 64, 32, 31],
        'W' => [127, 32, 24, 32, 127],
        'X' => [99, 20, 8, 20, 99],
        'Y' => [3, 4, 120, 4, 3],
        'Z' => [97, 81, 73, 69, 67],
        '0' => [62, 81, 73, 69, 62],
        '1' => [0, 66, 127, 64, 0],
        '2' => [98, 81, 73, 73, 70],
        '3' => [34, 65, 73, 73, 54],
        '4' => [24, 20, 18, 127, 16],
        '5' => [39, 69, 69, 69, 57],
        '6' => [62, 73, 73, 73, 50],
        '7' => [1, 113, 9, 5, 3],
        '8' => [54, 73, 73, 73, 54],
        '9' => [38, 73, 73, 73, 62],
        ' ' => [0; 5],
        '|' => [0, 0, 127, 0, 0],
        '-' => [8; 5],
        '_' => [64; 5],
        '.' => [0, 96, 96, 0, 0],
        '/' => [32, 16, 8, 4, 2],
        ':' => [0, 54, 54, 0, 0],
        _ => [2, 1, 81, 9, 6],
    }
}
