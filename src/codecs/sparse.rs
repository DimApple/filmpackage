//! Zero-run collapsing for files stored without compression (camera video,
//! raw camera files). Only used when a file contains a lot of all-zero
//! blocks, e.g. a pre-allocated clip from a recorder that lost power.
//!
//! Payload: a sequence of records `tag:u8 len:u64le [bytes]`,
//! tag 0 = literal bytes follow, tag 1 = `len` zero bytes.

use std::io::{self, Read, Write};

use anyhow::{Result, ensure};

pub const BLOCK: usize = 64 * 1024;
/// Worth collapsing once at least this much of the file is zero blocks.
pub const MIN_ZERO_BYTES: u64 = 4 * BLOCK as u64;

/// Count whole zero blocks while copying (used by the raw writer to decide
/// whether a sparse rewrite is worth it).
pub struct ZeroCounter<R> {
    pub inner: R,
    pub zero_bytes: u64,
    buf: Vec<u8>,
}

impl<R: Read> ZeroCounter<R> {
    pub fn new(inner: R) -> Self {
        ZeroCounter { inner, zero_bytes: 0, buf: vec![0; BLOCK] }
    }
    /// Copy everything to `out` in BLOCK-sized pieces; returns bytes copied.
    pub fn copy_to(&mut self, out: &mut dyn Write) -> io::Result<u64> {
        let mut total = 0;
        loop {
            let n = read_full(&mut self.inner, &mut self.buf)?;
            if n == 0 {
                return Ok(total);
            }
            if n == BLOCK && is_zero(&self.buf) {
                self.zero_bytes += BLOCK as u64;
            }
            out.write_all(&self.buf[..n])?;
            total += n as u64;
        }
    }
}

fn read_full(r: &mut impl Read, buf: &mut [u8]) -> io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match r.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(n)
}

fn is_zero(b: &[u8]) -> bool {
    let (pre, mid, post) = unsafe { b.align_to::<u128>() };
    pre.iter().all(|&x| x == 0) && mid.iter().all(|&x| x == 0) && post.iter().all(|&x| x == 0)
}

pub fn encode(src: &mut impl Read, out: &mut dyn Write) -> Result<()> {
    let mut buf = vec![0u8; BLOCK];
    let mut literal: Vec<u8> = Vec::new();
    let mut zeros: u64 = 0;
    let flush_lit = |lit: &mut Vec<u8>, out: &mut dyn Write| -> io::Result<()> {
        if !lit.is_empty() {
            out.write_all(&[0])?;
            out.write_all(&(lit.len() as u64).to_le_bytes())?;
            out.write_all(lit)?;
            lit.clear();
        }
        Ok(())
    };
    let flush_zero = |z: &mut u64, out: &mut dyn Write| -> io::Result<()> {
        if *z > 0 {
            out.write_all(&[1])?;
            out.write_all(&z.to_le_bytes())?;
            *z = 0;
        }
        Ok(())
    };
    loop {
        let n = read_full(src, &mut buf)?;
        if n == 0 {
            break;
        }
        if n == BLOCK && is_zero(&buf) {
            flush_lit(&mut literal, out)?;
            zeros += BLOCK as u64;
        } else {
            flush_zero(&mut zeros, out)?;
            literal.extend_from_slice(&buf[..n]);
            if literal.len() >= 16 * BLOCK {
                flush_lit(&mut literal, out)?;
            }
        }
    }
    flush_lit(&mut literal, out)?;
    flush_zero(&mut zeros, out)?;
    Ok(())
}

pub fn decode(src: &mut impl Read, out: &mut dyn Write) -> Result<()> {
    let zero = vec![0u8; BLOCK];
    let mut tag = [0u8; 1];
    loop {
        if read_full(src, &mut tag)? == 0 {
            return Ok(());
        }
        let mut lb = [0u8; 8];
        src.read_exact(&mut lb)?;
        let mut len = u64::from_le_bytes(lb);
        match tag[0] {
            0 => {
                let n = io::copy(&mut src.take(len), out)?;
                ensure!(n == len, "sparse payload truncated");
            }
            1 => {
                while len > 0 {
                    let k = len.min(BLOCK as u64) as usize;
                    out.write_all(&zero[..k])?;
                    len -= k as u64;
                }
            }
            _ => anyhow::bail!("bad sparse record"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let mut data = vec![7u8; 1000];
        data.extend(vec![0u8; BLOCK * 10]);
        data.extend((0..BLOCK * 3 + 17).map(|i| i as u8));
        data.extend(vec![0u8; BLOCK * 2 + 5]);
        let mut enc = Vec::new();
        encode(&mut &data[..], &mut enc).unwrap();
        assert!(enc.len() < data.len() / 2);
        let mut dec = Vec::new();
        decode(&mut &enc[..], &mut dec).unwrap();
        assert_eq!(dec, data);
    }
}
