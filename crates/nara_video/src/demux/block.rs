use super::{ebml::vint, *};
#[derive(Debug)]
pub(super) struct Block {
    pub track: u32,
    pub delta: i16,
    pub key: bool,
    pub invisible: bool,
    pub sizes: std::vec::IntoIter<usize>,
    pub payload: std::vec::IntoIter<u8>,
}
pub(super) fn parse(data: Vec<u8>, at: u64, max: usize) -> Result<Block> {
    let mut b = data.as_slice();
    let bad = || DemuxError::Malformed(at);
    let track = u32::try_from(vint(&mut b, at)?.0).map_err(|_| bad())?;
    if track == 0 || b.len() < 3 {
        return Err(bad());
    }
    let delta = i16::from_be_bytes([b[0], b[1]]);
    let flags = b[2];
    b = &b[3..];
    let lace = (flags >> 1) & 3;
    let mut sizes = vec![];
    if lace != 0 {
        let count = usize::from(*b.first().ok_or_else(bad)?) + 1;
        b = &b[1..];
        if count < 2 {
            return Err(bad());
        }
        match lace {
            1 => {
                for _ in 1..count {
                    let mut n = 0usize;
                    loop {
                        let x = *b.first().ok_or_else(bad)?;
                        b = &b[1..];
                        n = n.checked_add(usize::from(x)).ok_or_else(bad)?;
                        if x != 255 {
                            break;
                        }
                    }
                    sizes.push(n)
                }
            }
            2 => {
                if !b.len().is_multiple_of(count) {
                    return Err(bad());
                }
                sizes.resize(count - 1, b.len() / count)
            }
            _ => {
                let mut prev = vint(&mut b, at)?.0 as i128;
                for i in 1..count {
                    if i > 1 {
                        let (v, n) = vint(&mut b, at)?;
                        prev += i128::from(v) - ((1i128 << (7 * n - 1)) - 1)
                    }
                    if prev <= 0 || prev > max as i128 {
                        return Err(bad());
                    }
                    sizes.push(prev as usize)
                }
            }
        }
    }
    let sum = sizes
        .iter()
        .copied()
        .try_fold(0usize, usize::checked_add)
        .ok_or_else(bad)?;
    sizes.push(b.len().checked_sub(sum).ok_or_else(bad)?);
    if sizes.iter().any(|&n| n == 0 || n > max) {
        return Err(bad());
    }
    let header = data.len() - b.len();
    let mut payload = data.into_iter();
    payload.nth(header - 1);
    Ok(Block {
        track,
        delta,
        key: flags & 128 != 0,
        invisible: flags & 8 != 0,
        sizes: sizes.into_iter(),
        payload,
    })
}
#[test]
fn lacing() {
    for (flag, tail) in [(2, vec![2, 2, 2]), (4, vec![2]), (6, vec![2, 130, 191])] {
        let mut b = vec![129, 255, 255, flag];
        b.extend(tail);
        b.extend(0..6);
        let p = parse(b.clone(), 0, 16).unwrap();
        assert_eq!(p.delta, -1);
        assert_eq!(p.sizes.as_slice(), &[2, 2, 2]);
        assert!(p.payload.eq(0..6));
        for n in 0..5 {
            assert!(parse(b[..n].to_vec(), 0, 16).is_err())
        }
    }
}
