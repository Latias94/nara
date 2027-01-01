//! Version-one little-endian checkpoint primitives, independent of native solvers.
mod envelope;
mod reader;
mod writer;
pub use envelope::{frame, split_frame};
pub use reader::Reader;
use std::collections::BTreeSet;
pub use writer::Writer;

/// Each solver supplies its own identity mapping and checkpoint error.
pub trait Codec {
    type Bindings;
    type Entities<'a>;
    type Error;
    const INVALID: Self::Error;
}

pub trait Wire<C: Codec>: Sized {
    const MIN_WIRE_BYTES: usize;
    fn write(&self, writer: &mut Writer<C>) -> Result<(), C::Error>;
    fn read(reader: &mut Reader<C>) -> Result<Self, C::Error>;
}
macro_rules! number {
    ($t:ty) => {
        impl<C: Codec> Wire<C> for $t {
            const MIN_WIRE_BYTES: usize = size_of::<Self>();
            fn write(&self, w: &mut Writer<C>) -> Result<(), C::Error> {
                if !(*self as f64).is_finite() {
                    return Err(C::INVALID);
                }
                w.data.extend(self.to_le_bytes());
                Ok(())
            }
            fn read(r: &mut Reader<C>) -> Result<Self, C::Error> {
                let x = Self::from_le_bytes(r.take()?);
                if !(x as f64).is_finite() {
                    return Err(C::INVALID);
                }
                Ok(x)
            }
        }
    };
}
number!(u32);
number!(u64);
number!(f32);
number!(f64);
impl<C: Codec> Wire<C> for usize {
    const MIN_WIRE_BYTES: usize = 4;
    fn write(&self, w: &mut Writer<C>) -> Result<(), C::Error> {
        w.put(u32::try_from(*self).map_err(|_| C::INVALID)?)
    }
    fn read(r: &mut Reader<C>) -> Result<Self, C::Error> {
        usize::try_from(u32::read(r)?).map_err(|_| C::INVALID)
    }
}
impl<C: Codec> Wire<C> for bool {
    const MIN_WIRE_BYTES: usize = 4;
    fn write(&self, w: &mut Writer<C>) -> Result<(), C::Error> {
        w.put(u32::from(*self))
    }
    fn read(r: &mut Reader<C>) -> Result<Self, C::Error> {
        match u32::read(r)? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(C::INVALID),
        }
    }
}
impl<C: Codec, T: Wire<C>> Wire<C> for Option<T> {
    const MIN_WIRE_BYTES: usize = <bool as Wire<C>>::MIN_WIRE_BYTES;
    fn write(&self, w: &mut Writer<C>) -> Result<(), C::Error> {
        w.put(self.is_some())?;
        if let Some(v) = self {
            v.write(w)?;
        }
        Ok(())
    }
    fn read(r: &mut Reader<C>) -> Result<Self, C::Error> {
        if r.get()? {
            Ok(Some(r.get()?))
        } else {
            Ok(None)
        }
    }
}
impl<C: Codec, A: Wire<C>, B: Wire<C>> Wire<C> for (A, B) {
    const MIN_WIRE_BYTES: usize = A::MIN_WIRE_BYTES + B::MIN_WIRE_BYTES;
    fn write(&self, w: &mut Writer<C>) -> Result<(), C::Error> {
        self.0.write(w)?;
        self.1.write(w)
    }
    fn read(r: &mut Reader<C>) -> Result<Self, C::Error> {
        Ok((r.get()?, r.get()?))
    }
}
impl<C: Codec, T: Wire<C> + Ord> Wire<C> for BTreeSet<T> {
    const MIN_WIRE_BYTES: usize = 4;
    fn write(&self, w: &mut Writer<C>) -> Result<(), C::Error> {
        w.put(self.len())?;
        for x in self {
            x.write(w)?;
        }
        Ok(())
    }
    fn read(r: &mut Reader<C>) -> Result<Self, C::Error> {
        let mut out = Self::new();
        for _ in 0..r.count::<T>()? {
            if !out.insert(r.get()?) {
                return Err(C::INVALID);
            }
        }
        Ok(out)
    }
}
impl<C: Codec, T: Wire<C>> Wire<C> for Vec<T> {
    const MIN_WIRE_BYTES: usize = 4;
    fn write(&self, w: &mut Writer<C>) -> Result<(), C::Error> {
        w.put(self.len())?;
        for x in self {
            x.write(w)?;
        }
        Ok(())
    }
    fn read(r: &mut Reader<C>) -> Result<Self, C::Error> {
        (0..r.count::<T>()?).map(|_| r.get()).collect()
    }
}
impl<C: Codec, T: Wire<C> + Default + Copy, const N: usize> Wire<C> for [T; N] {
    const MIN_WIRE_BYTES: usize = T::MIN_WIRE_BYTES * N;
    fn write(&self, w: &mut Writer<C>) -> Result<(), C::Error> {
        for x in self {
            x.write(w)?;
        }
        Ok(())
    }
    fn read(r: &mut Reader<C>) -> Result<Self, C::Error> {
        let mut a = [T::default(); N];
        for x in &mut a {
            *x = r.get()?;
        }
        Ok(a)
    }
}
macro_rules! vector {
    ($t:ty, $n:expr) => {
        impl<C: Codec> Wire<C> for $t {
            const MIN_WIRE_BYTES: usize = <[f32; $n] as Wire<C>>::MIN_WIRE_BYTES;
            fn write(&self, w: &mut Writer<C>) -> Result<(), C::Error> {
                w.put(self.to_array())
            }
            fn read(r: &mut Reader<C>) -> Result<Self, C::Error> {
                Ok(Self::from_array(r.get()?))
            }
        }
    };
}
vector!(nara_core::Vec2, 2);
vector!(nara_core::Vec3, 3);
vector!(nara_core::Quat, 4);

#[cfg(test)]
mod tests {
    use super::*;
    struct Plain;
    impl Codec for Plain {
        type Bindings = ();
        type Entities<'a> = ();
        type Error = ();
        const INVALID: () = ();
    }

    #[test]
    fn v1_primitives_are_strict_and_layout_independent() {
        let mut w = Writer::<Plain> {
            data: Vec::new(),
            bindings: &(),
        };
        w.put(true).unwrap();
        w.put(0x12345678_u32).unwrap();
        assert_eq!(w.data, [1, 0, 0, 0, 0x78, 0x56, 0x34, 0x12]);
        assert!(w.put(f32::INFINITY).is_err());
        assert_eq!(<nara_core::Vec3 as Wire<Plain>>::MIN_WIRE_BYTES, 12);
        #[cfg(target_pointer_width = "64")]
        assert!(w.put(usize::MAX).is_err());
        let mut r = Reader::<Plain> {
            data: &[2, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0],
            entities: (),
        };
        assert!(r.get::<BTreeSet<u32>>().is_err());
        r.data = &[2, 0, 0, 0];
        assert!(r.get::<bool>().is_err());
        assert!(r.get::<u64>().is_err());
    }
}
