//! Shared security and encoding helpers for local-machine IPC protocols.

use std::{
    io,
    ops::{Deref, DerefMut},
    sync::atomic::{Ordering, compiler_fence},
    time::{Duration, Instant},
};

/// Shared bounded I/O chunk size for framed local IPC transports (`dev_channel` & `editor_ipc`).
pub(crate) const IO_CHUNK_BYTES: usize = 64 * 1024;

/// Recompute before every blocking syscall, including retries and direction changes.
pub(crate) fn remaining_io_time(deadline: Instant) -> io::Result<Duration> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|d| !d.is_zero())
        .ok_or_else(|| io::ErrorKind::TimedOut.into())
}

/// Overwrites every byte in `bytes` with zero using volatile stores and a compiler fence.
pub fn zeroize_bytes(bytes: &mut [u8]) {
    for byte in bytes {
        // SAFETY: `byte` is a valid, uniquely borrowed, aligned pointer to a live `u8`.
        unsafe { std::ptr::write_volatile(byte, 0) };
    }
    compiler_fence(Ordering::SeqCst);
}

/// Take ownership of the allocation so even spare capacity can be wiped safely.
pub fn zeroize_str(secret: &mut String) {
    drop(ZeroizingBytes::new(std::mem::take(secret).into_bytes()));
}

/// Owned byte buffer whose contents are zeroized on drop.
#[derive(Default)]
pub struct ZeroizingBytes(Vec<u8>);

impl ZeroizingBytes {
    #[must_use]
    pub const fn new(bytes: Vec<u8>) -> Self {
        Self(bytes)
    }

    pub fn as_vec_mut(&mut self) -> &mut Vec<u8> {
        &mut self.0
    }
}

impl From<Vec<u8>> for ZeroizingBytes {
    fn from(bytes: Vec<u8>) -> Self {
        Self(bytes)
    }
}

impl Deref for ZeroizingBytes {
    type Target = [u8];

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DerefMut for ZeroizingBytes {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl AsRef<[u8]> for ZeroizingBytes {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

impl Drop for ZeroizingBytes {
    fn drop(&mut self) {
        self.0.resize(self.0.capacity(), 0);
        zeroize_bytes(&mut self.0);
    }
}

/// Fixed-size stack byte array whose contents are zeroized on drop.
pub struct ZeroizingArray<const N: usize>([u8; N]);

impl<const N: usize> ZeroizingArray<N> {
    #[must_use]
    pub const fn new(bytes: [u8; N]) -> Self {
        Self(bytes)
    }
}

impl<const N: usize> Deref for ZeroizingArray<N> {
    type Target = [u8; N];

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<const N: usize> DerefMut for ZeroizingArray<N> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl<const N: usize> Drop for ZeroizingArray<N> {
    fn drop(&mut self) {
        zeroize_bytes(&mut self.0);
    }
}

/// Constant-time equality comparison for secret token slices backed by `blake3::Hash::eq`.
#[must_use]
pub fn constant_time_eq(expected: &[u8], supplied: &[u8]) -> bool {
    let hashes_equal = blake3::hash(expected) == blake3::hash(supplied);
    hashes_equal && expected.len() == supplied.len()
}

/// Encodes `bytes` as lowercase hexadecimal.
#[must_use]
pub fn encode_hex_lower(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        output.push(char::from(DIGITS[usize::from(byte >> 4)]));
        output.push(char::from(DIGITS[usize::from(byte & 0x0f)]));
    }
    output
}

/// Decodes one ASCII hex character into its 4-bit value.
#[must_use]
pub const fn decode_hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[test]
fn clearing_owned_text_consumes_the_allocation() {
    let mut secret = String::with_capacity(64);
    secret.push_str("sample-λ");
    zeroize_str(&mut secret);
    assert!(secret.is_empty());
    assert_eq!(secret.capacity(), 0);
    let mut bytes = [42; 32];
    zeroize_bytes(&mut bytes);
    assert_eq!(bytes, [0; 32]);
}
