use super::{Codec, Wire};

/// Append-only output and the sending world's entity lookup.
pub struct Writer<'a, C: Codec> {
    pub data: Vec<u8>,
    pub bindings: &'a C::Bindings,
}
impl<C: Codec> Writer<'_, C> {
    pub fn put<T: Wire<C>>(&mut self, value: T) -> Result<(), C::Error> {
        value.write(self)
    }
}
