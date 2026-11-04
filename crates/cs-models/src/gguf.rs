//! A strict, bounds-checked GGUF (v2/v3) reader and a minimal writer.
//!
//! The reader parses the header, metadata key/value pairs and tensor infos
//! from an in-memory prefix of a file. It never panics, never allocates more
//! than the input could justify, and rejects anything ambiguous: duplicate
//! keys or tensor names, unknown value or tensor types, nested arrays,
//! zero-sized dimensions, misaligned or overlapping tensors, and invalid
//! alignment.
//!
//! The writer ([`GgufBuilder`]) produces files in the same layout as ggml's
//! own writer: metadata, tensor infos, padding to the alignment, then each
//! tensor's data padded to the alignment. It is used for slice GGUFs and in
//! tests.

use std::collections::HashSet;
use std::ops::Range;

/// GGUF magic, "GGUF" read as little-endian u32.
pub const GGUF_MAGIC: u32 = 0x4655_4747;
/// Default data alignment when `general.alignment` is absent.
pub const DEFAULT_ALIGNMENT: u32 = 32;
/// Longest tensor name (GGML_MAX_NAME - 1).
pub const MAX_TENSOR_NAME: usize = 63;
/// Most dimensions per tensor (GGML_MAX_DIMS).
pub const MAX_DIMS: usize = 4;
/// Longest metadata key.
pub const MAX_KEY_LEN: usize = 1024;
/// Longest string value.
pub const MAX_STRING_LEN: usize = 16 * 1024 * 1024;
/// Most elements in one array value.
pub const MAX_ARRAY_LEN: u64 = 1 << 24;
/// Most metadata entries.
pub const MAX_KV: u64 = 1 << 16;
/// Most tensors.
pub const MAX_TENSORS: u64 = 1 << 16;

/// GGUF parsing failure.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum GgufError {
    /// The input ended early. When parsing a file prefix, read more and retry.
    #[error("truncated GGUF header (need at least {needed} bytes)")]
    Truncated {
        /// Minimum total input length that might succeed.
        needed: u64,
    },
    /// Structurally invalid.
    #[error("invalid GGUF: {0}")]
    Invalid(String),
    /// Valid but not supported (version, type).
    #[error("unsupported GGUF: {0}")]
    Unsupported(String),
}

fn invalid<T>(s: impl Into<String>) -> Result<T, GgufError> {
    Err(GgufError::Invalid(s.into()))
}

/// ggml tensor element types with their block size and block byte size.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct GgmlType(u32);

impl GgmlType {
    /// F32.
    pub const F32: GgmlType = GgmlType(0);
    /// F16.
    pub const F16: GgmlType = GgmlType(1);
    /// Q4_0.
    pub const Q4_0: GgmlType = GgmlType(2);
    /// Q8_0.
    pub const Q8_0: GgmlType = GgmlType(8);
    /// Q4_K.
    pub const Q4_K: GgmlType = GgmlType(12);
    /// Q6_K.
    pub const Q6_K: GgmlType = GgmlType(14);
    /// BF16.
    pub const BF16: GgmlType = GgmlType(30);

    /// Known type from its id, or `None`.
    pub fn from_u32(v: u32) -> Option<Self> {
        Self(v).layout().map(|_| Self(v))
    }

    /// The id.
    pub fn id(self) -> u32 {
        self.0
    }

    /// `(block_size, type_size)` as in ggml's type traits.
    pub fn layout(self) -> Option<(u64, u64)> {
        Some(match self.0 {
            0 => (1, 4),      // F32
            1 => (1, 2),      // F16
            2 => (32, 18),    // Q4_0
            3 => (32, 20),    // Q4_1
            6 => (32, 22),    // Q5_0
            7 => (32, 24),    // Q5_1
            8 => (32, 34),    // Q8_0
            9 => (32, 36),    // Q8_1
            10 => (256, 84),  // Q2_K
            11 => (256, 110), // Q3_K
            12 => (256, 144), // Q4_K
            13 => (256, 176), // Q5_K
            14 => (256, 210), // Q6_K
            15 => (256, 292), // Q8_K
            16 => (256, 66),  // IQ2_XXS
            17 => (256, 74),  // IQ2_XS
            18 => (256, 98),  // IQ3_XXS
            19 => (256, 50),  // IQ1_S
            20 => (32, 18),   // IQ4_NL
            21 => (256, 110), // IQ3_S
            22 => (256, 82),  // IQ2_S
            23 => (256, 136), // IQ4_XS
            24 => (1, 1),     // I8
            25 => (1, 2),     // I16
            26 => (1, 4),     // I32
            27 => (1, 8),     // I64
            28 => (1, 8),     // F64
            29 => (256, 56),  // IQ1_M
            30 => (1, 2),     // BF16
            34 => (256, 54),  // TQ1_0
            35 => (256, 66),  // TQ2_0
            39 => (32, 17),   // MXFP4
            _ => return None,
        })
    }

    /// Bytes for a tensor of this type and shape, or `None` if the first
    /// dimension is not a multiple of the block size or the size overflows.
    pub fn nbytes(self, dims: &[u64]) -> Option<u64> {
        let (blk, ts) = self.layout()?;
        let (&ne0, rest) = dims.split_first()?;
        if ne0 % blk != 0 {
            return None;
        }
        let mut n = (ne0 / blk).checked_mul(ts)?;
        for &d in rest {
            n = n.checked_mul(d)?;
        }
        Some(n)
    }
}

/// A metadata value.
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    /// Type 0.
    U8(u8),
    /// Type 1.
    I8(i8),
    /// Type 2.
    U16(u16),
    /// Type 3.
    I16(i16),
    /// Type 4.
    U32(u32),
    /// Type 5.
    I32(i32),
    /// Type 6.
    F32(f32),
    /// Type 7.
    Bool(bool),
    /// Type 8.
    String(String),
    /// Type 9: elements share one non-array type id.
    Array(u32, Vec<Value>),
    /// Type 10.
    U64(u64),
    /// Type 11.
    I64(i64),
    /// Type 12.
    F64(f64),
}

impl Value {
    fn type_id(&self) -> u32 {
        match self {
            Value::U8(_) => 0,
            Value::I8(_) => 1,
            Value::U16(_) => 2,
            Value::I16(_) => 3,
            Value::U32(_) => 4,
            Value::I32(_) => 5,
            Value::F32(_) => 6,
            Value::Bool(_) => 7,
            Value::String(_) => 8,
            Value::Array(..) => 9,
            Value::U64(_) => 10,
            Value::I64(_) => 11,
            Value::F64(_) => 12,
        }
    }

    /// Non-negative integer value of any integer type.
    pub fn as_u64(&self) -> Option<u64> {
        match *self {
            Value::U8(v) => Some(u64::from(v)),
            Value::U16(v) => Some(u64::from(v)),
            Value::U32(v) => Some(u64::from(v)),
            Value::U64(v) => Some(v),
            Value::I8(v) => u64::try_from(v).ok(),
            Value::I16(v) => u64::try_from(v).ok(),
            Value::I32(v) => u64::try_from(v).ok(),
            Value::I64(v) => u64::try_from(v).ok(),
            _ => None,
        }
    }

    /// String value.
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Value::String(s) => Some(s),
            _ => None,
        }
    }

    /// Array length, if an array.
    pub fn array_len(&self) -> Option<usize> {
        match self {
            Value::Array(_, v) => Some(v.len()),
            _ => None,
        }
    }
}

/// One tensor info entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TensorInfo {
    /// Tensor name.
    pub name: String,
    /// Element type.
    pub ggml_type: GgmlType,
    /// Dimensions, innermost first (ggml `ne`).
    pub dims: Vec<u64>,
    /// Offset relative to the start of the data section.
    pub offset: u64,
    /// Data size in bytes.
    pub size: u64,
}

/// A parsed GGUF header.
#[derive(Debug, Clone, PartialEq)]
pub struct Gguf {
    /// File format version (2 or 3).
    pub version: u32,
    /// Data alignment.
    pub alignment: u32,
    /// Metadata in file order.
    pub kv: Vec<(String, Value)>,
    /// Byte range of the raw metadata section within the input.
    pub kv_range: Range<usize>,
    /// Tensor infos in file order.
    pub tensors: Vec<TensorInfo>,
    /// Absolute offset of the data section (= header blob length).
    pub data_offset: u64,
}

impl Gguf {
    /// Look up a metadata value.
    pub fn get(&self, key: &str) -> Option<&Value> {
        self.kv.iter().find(|(k, _)| k == key).map(|(_, v)| v)
    }

    /// End of the last tensor's data, absolute.
    pub fn data_end(&self) -> u64 {
        self.tensors
            .iter()
            .map(|t| self.data_offset + t.offset + t.size)
            .max()
            .unwrap_or(self.data_offset)
    }
}

struct Cur<'a> {
    b: &'a [u8],
    p: usize,
}

impl<'a> Cur<'a> {
    fn take(&mut self, n: u64) -> Result<&'a [u8], GgufError> {
        let end = (self.p as u64)
            .checked_add(n)
            .ok_or(GgufError::Truncated { needed: u64::MAX })?;
        if end > self.b.len() as u64 {
            return Err(GgufError::Truncated { needed: end });
        }
        let s = &self.b[self.p..end as usize];
        self.p = end as usize;
        Ok(s)
    }

    fn arr<const N: usize>(&mut self) -> Result<[u8; N], GgufError> {
        let s = self.take(N as u64)?;
        let mut a = [0u8; N];
        a.copy_from_slice(s);
        Ok(a)
    }

    fn u32(&mut self) -> Result<u32, GgufError> {
        Ok(u32::from_le_bytes(self.arr()?))
    }

    fn u64(&mut self) -> Result<u64, GgufError> {
        Ok(u64::from_le_bytes(self.arr()?))
    }

    fn string(&mut self, max: usize, what: &str) -> Result<String, GgufError> {
        let len = self.u64()?;
        if len > max as u64 {
            return invalid(format!("{what} length {len} exceeds {max}"));
        }
        let s = self.take(len)?;
        String::from_utf8(s.to_vec()).or_else(|_| invalid(format!("{what} is not UTF-8")))
    }

    fn scalar(&mut self, ty: u32) -> Result<Value, GgufError> {
        Ok(match ty {
            0 => Value::U8(self.arr::<1>()?[0]),
            1 => Value::I8(i8::from_le_bytes(self.arr()?)),
            2 => Value::U16(u16::from_le_bytes(self.arr()?)),
            3 => Value::I16(i16::from_le_bytes(self.arr()?)),
            4 => Value::U32(self.u32()?),
            5 => Value::I32(i32::from_le_bytes(self.arr()?)),
            6 => Value::F32(f32::from_le_bytes(self.arr()?)),
            7 => match self.arr::<1>()?[0] {
                0 => Value::Bool(false),
                1 => Value::Bool(true),
                b => return invalid(format!("bool byte {b}")),
            },
            8 => Value::String(self.string(MAX_STRING_LEN, "string value")?),
            10 => Value::U64(self.u64()?),
            11 => Value::I64(i64::from_le_bytes(self.arr()?)),
            12 => Value::F64(f64::from_le_bytes(self.arr()?)),
            9 => return Err(GgufError::Unsupported("nested arrays".into())),
            t => return invalid(format!("unknown value type {t}")),
        })
    }

    fn value(&mut self, ty: u32) -> Result<Value, GgufError> {
        if ty != 9 {
            return self.scalar(ty);
        }
        let et = self.u32()?;
        let n = self.u64()?;
        if n > MAX_ARRAY_LEN {
            return invalid(format!("array length {n} exceeds {MAX_ARRAY_LEN}"));
        }
        let min = match et {
            0 | 1 | 7 => 1,
            2 | 3 => 2,
            4..=6 => 4,
            8 | 10..=12 => 8,
            9 => return Err(GgufError::Unsupported("nested arrays".into())),
            t => return invalid(format!("unknown array element type {t}")),
        };
        let need = n.saturating_mul(min);
        let have = (self.b.len() - self.p) as u64;
        if need > have {
            return Err(GgufError::Truncated {
                needed: (self.p as u64).saturating_add(need),
            });
        }
        let mut v = Vec::with_capacity(n as usize);
        for _ in 0..n {
            v.push(self.scalar(et)?);
        }
        Ok(Value::Array(et, v))
    }
}

fn align_up(x: u64, a: u64) -> Option<u64> {
    x.checked_add(a - 1).map(|v| v / a * a)
}

/// Parse a GGUF header from the start of `bytes` (which may be only a
/// prefix of the file).
///
/// If `file_len` is given, tensor data must lie within it. Returns
/// [`GgufError::Truncated`] when the header extends past `bytes`.
pub fn parse(bytes: &[u8], file_len: Option<u64>) -> Result<Gguf, GgufError> {
    let mut c = Cur { b: bytes, p: 0 };
    if c.u32()? != GGUF_MAGIC {
        return invalid("bad magic");
    }
    let version = c.u32()?;
    if version != 2 && version != 3 {
        return Err(GgufError::Unsupported(format!("version {version}")));
    }
    let n_tensors = c.u64()?;
    let n_kv = c.u64()?;
    if n_tensors > MAX_TENSORS {
        return invalid(format!("{n_tensors} tensors exceeds {MAX_TENSORS}"));
    }
    if n_kv > MAX_KV {
        return invalid(format!("{n_kv} metadata entries exceeds {MAX_KV}"));
    }
    let kv_start = c.p;
    let mut keys = HashSet::new();
    let mut kv = Vec::new();
    let mut alignment = DEFAULT_ALIGNMENT;
    for _ in 0..n_kv {
        let k = c.string(MAX_KEY_LEN, "key")?;
        if k.is_empty() {
            return invalid("empty key");
        }
        let ty = c.u32()?;
        let v = c.value(ty)?;
        if k == "general.alignment" {
            match v {
                Value::U32(a) if a != 0 && a.is_power_of_two() => alignment = a,
                _ => return invalid("general.alignment must be a non-zero power-of-two u32"),
            }
        }
        if !keys.insert(k.clone()) {
            return invalid(format!("duplicate key {k}"));
        }
        kv.push((k, v));
    }
    let kv_range = kv_start..c.p;

    let mut names = HashSet::new();
    let mut tensors = Vec::new();
    for _ in 0..n_tensors {
        let name = c.string(MAX_TENSOR_NAME, "tensor name")?;
        if name.is_empty() {
            return invalid("empty tensor name");
        }
        let nd = c.u32()?;
        if nd == 0 || nd as usize > MAX_DIMS {
            return invalid(format!("tensor {name}: {nd} dimensions"));
        }
        let mut dims = Vec::with_capacity(nd as usize);
        for _ in 0..nd {
            let d = c.u64()?;
            if d == 0 || d > i64::MAX as u64 {
                return invalid(format!("tensor {name}: dimension {d}"));
            }
            dims.push(d);
        }
        let t = c.u32()?;
        let ggml_type = GgmlType::from_u32(t)
            .ok_or_else(|| GgufError::Unsupported(format!("tensor {name}: ggml type {t}")))?;
        let offset = c.u64()?;
        if offset % u64::from(alignment) != 0 {
            return invalid(format!("tensor {name}: offset {offset} not aligned"));
        }
        let size = ggml_type
            .nbytes(&dims)
            .ok_or_else(|| GgufError::Invalid(format!("tensor {name}: bad shape for type")))?;
        if size == 0 {
            return invalid(format!("tensor {name}: empty"));
        }
        if !names.insert(name.clone()) {
            return invalid(format!("duplicate tensor {name}"));
        }
        tensors.push(TensorInfo {
            name,
            ggml_type,
            dims,
            offset,
            size,
        });
    }
    let data_offset = align_up(c.p as u64, u64::from(alignment))
        .ok_or_else(|| GgufError::Invalid("header too large".into()))?;

    if file_len.is_some_and(|fl| data_offset > fl) {
        return invalid("data section starts past end of file");
    }

    // No two tensors may overlap.
    let mut spans: Vec<(u64, u64)> = Vec::with_capacity(tensors.len());
    for t in &tensors {
        let end = t
            .offset
            .checked_add(t.size)
            .and_then(|e| e.checked_add(data_offset))
            .ok_or_else(|| GgufError::Invalid(format!("tensor {}: offset overflow", t.name)))?;
        spans.push((t.offset, end - data_offset));
        if let Some(fl) = file_len {
            if end > fl {
                return invalid(format!("tensor {} extends past end of file", t.name));
            }
        }
    }
    spans.sort_unstable();
    if spans.windows(2).any(|w| w[0].1 > w[1].0) {
        return invalid("overlapping tensors");
    }
    Ok(Gguf {
        version,
        alignment,
        kv,
        kv_range,
        tensors,
        data_offset,
    })
}

/// Largest header [`read_header`] will load.
pub const MAX_HEADER_BYTES: u64 = 512 * 1024 * 1024;

/// Read and parse the header of a GGUF file, growing the read buffer as
/// needed. Returns the header and the raw header blob
/// (`bytes[..data_offset]`).
pub fn read_header(file: &mut std::fs::File) -> Result<(Gguf, Vec<u8>), crate::ModelError> {
    use std::io::{Read, Seek, SeekFrom};
    let file_len = file.metadata()?.len();
    let mut want = file_len.min(1 << 20);
    loop {
        file.seek(SeekFrom::Start(0))?;
        let mut buf = Vec::with_capacity(want as usize);
        file.by_ref().take(want).read_to_end(&mut buf)?;
        match parse(&buf, Some(file_len)) {
            Ok(g) => {
                if g.data_offset > file_len {
                    return Err(GgufError::Invalid("header padding past end of file".into()).into());
                }
                if (buf.len() as u64) < g.data_offset {
                    // Padding lies beyond what we read; read the rest.
                    file.seek(SeekFrom::Start(buf.len() as u64))?;
                    let extra = g.data_offset - buf.len() as u64;
                    file.by_ref().take(extra).read_to_end(&mut buf)?;
                }
                buf.truncate(g.data_offset as usize);
                return Ok((g, buf));
            }
            Err(GgufError::Truncated { needed }) if want < file_len && want < MAX_HEADER_BYTES => {
                want = needed
                    .max(want.saturating_mul(2))
                    .min(file_len)
                    .min(MAX_HEADER_BYTES);
            }
            Err(e) => return Err(e.into()),
        }
    }
}

fn put_str(out: &mut Vec<u8>, s: &str) {
    out.extend_from_slice(&(s.len() as u64).to_le_bytes());
    out.extend_from_slice(s.as_bytes());
}

fn put_value(out: &mut Vec<u8>, v: &Value) {
    match v {
        Value::U8(x) => out.push(*x),
        Value::I8(x) => out.extend_from_slice(&x.to_le_bytes()),
        Value::U16(x) => out.extend_from_slice(&x.to_le_bytes()),
        Value::I16(x) => out.extend_from_slice(&x.to_le_bytes()),
        Value::U32(x) => out.extend_from_slice(&x.to_le_bytes()),
        Value::I32(x) => out.extend_from_slice(&x.to_le_bytes()),
        Value::F32(x) => out.extend_from_slice(&x.to_le_bytes()),
        Value::Bool(x) => out.push(u8::from(*x)),
        Value::String(s) => put_str(out, s),
        Value::Array(et, items) => {
            out.extend_from_slice(&et.to_le_bytes());
            out.extend_from_slice(&(items.len() as u64).to_le_bytes());
            for i in items {
                put_value(out, i);
            }
        }
        Value::U64(x) => out.extend_from_slice(&x.to_le_bytes()),
        Value::I64(x) => out.extend_from_slice(&x.to_le_bytes()),
        Value::F64(x) => out.extend_from_slice(&x.to_le_bytes()),
    }
}

/// Encode metadata entries in GGUF form (the bytes of a KV section).
pub fn encode_kv(kv: &[(String, Value)]) -> Vec<u8> {
    let mut out = Vec::new();
    for (k, v) in kv {
        put_str(&mut out, k);
        out.extend_from_slice(&v.type_id().to_le_bytes());
        put_value(&mut out, v);
    }
    out
}

/// Header for a file whose tensors are laid out back to back from offset 0,
/// each padded to `alignment`. `kv_bytes` is a raw metadata section holding
/// `n_kv` entries. Returns the header blob (including padding to the data
/// section) and the relative offset of each tensor.
pub fn layout_header(
    version: u32,
    alignment: u32,
    n_kv: u64,
    kv_bytes: &[u8],
    tensors: &[(&str, GgmlType, &[u64], u64)],
) -> Result<(Vec<u8>, Vec<u64>), GgufError> {
    if alignment == 0 || !alignment.is_power_of_two() {
        return invalid("alignment must be a power of two");
    }
    let a = u64::from(alignment);
    let mut out = Vec::new();
    out.extend_from_slice(&GGUF_MAGIC.to_le_bytes());
    out.extend_from_slice(&version.to_le_bytes());
    out.extend_from_slice(&(tensors.len() as u64).to_le_bytes());
    out.extend_from_slice(&n_kv.to_le_bytes());
    out.extend_from_slice(kv_bytes);
    let mut offsets = Vec::with_capacity(tensors.len());
    let mut off = 0u64;
    for (name, ty, dims, size) in tensors {
        put_str(&mut out, name);
        out.extend_from_slice(&(dims.len() as u32).to_le_bytes());
        for d in *dims {
            out.extend_from_slice(&d.to_le_bytes());
        }
        out.extend_from_slice(&ty.id().to_le_bytes());
        out.extend_from_slice(&off.to_le_bytes());
        offsets.push(off);
        off = align_up(off + size, a).ok_or_else(|| GgufError::Invalid("too large".into()))?;
    }
    let padded =
        align_up(out.len() as u64, a).ok_or_else(|| GgufError::Invalid("too large".into()))?;
    out.resize(padded as usize, 0);
    Ok((out, offsets))
}

/// Number of zero bytes to append after `size` bytes of data to reach the
/// alignment.
pub fn padding(size: u64, alignment: u32) -> u64 {
    let a = u64::from(alignment.max(1));
    (a - size % a) % a
}

/// Builds a complete GGUF file in memory. For tests and tooling.
#[derive(Debug, Clone, Default)]
pub struct GgufBuilder {
    kv: Vec<(String, Value)>,
    tensors: Vec<(String, GgmlType, Vec<u64>, Vec<u8>)>,
    alignment: Option<u32>,
}

impl GgufBuilder {
    /// Empty builder.
    pub fn new() -> Self {
        Self::default()
    }

    /// Add a metadata entry.
    pub fn kv(mut self, key: &str, v: Value) -> Self {
        self.kv.push((key.to_owned(), v));
        self
    }

    /// Set `general.alignment`.
    pub fn alignment(mut self, a: u32) -> Self {
        self.alignment = Some(a);
        self
    }

    /// Add a tensor with its raw data.
    pub fn tensor(mut self, name: &str, ty: GgmlType, dims: &[u64], data: Vec<u8>) -> Self {
        self.tensors
            .push((name.to_owned(), ty, dims.to_vec(), data));
        self
    }

    /// Serialise. The result parses with [`parse`].
    pub fn build(&self) -> Result<Vec<u8>, GgufError> {
        let mut kv = self.kv.clone();
        if let Some(a) = self.alignment {
            kv.push(("general.alignment".into(), Value::U32(a)));
        }
        let alignment = self.alignment.unwrap_or(DEFAULT_ALIGNMENT);
        let infos: Vec<(&str, GgmlType, &[u64], u64)> = self
            .tensors
            .iter()
            .map(|(n, t, d, data)| (n.as_str(), *t, d.as_slice(), data.len() as u64))
            .collect();
        let (mut out, _) = layout_header(3, alignment, kv.len() as u64, &encode_kv(&kv), &infos)?;
        for (_, _, _, data) in &self.tensors {
            out.extend_from_slice(data);
            out.resize(
                out.len() + padding(data.len() as u64, alignment) as usize,
                0,
            );
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> GgufBuilder {
        GgufBuilder::new()
            .kv("general.architecture", Value::String("llama".into()))
            .kv("llama.block_count", Value::U32(2))
            .kv(
                "tokenizer.ggml.tokens",
                Value::Array(
                    8,
                    vec![Value::String("a".into()), Value::String("b".into())],
                ),
            )
            .tensor("token_embd.weight", GgmlType::F32, &[4, 2], vec![1; 32])
            .tensor("blk.0.attn_q.weight", GgmlType::F16, &[4, 4], vec![2; 32])
            .tensor("blk.1.attn_q.weight", GgmlType::Q8_0, &[32, 1], vec![3; 34])
    }

    #[test]
    fn builder_output_parses() {
        let b = sample().build().unwrap();
        let g = parse(&b, Some(b.len() as u64)).unwrap();
        assert_eq!(g.version, 3);
        assert_eq!(g.alignment, 32);
        assert_eq!(g.tensors.len(), 3);
        assert_eq!(g.data_offset % 32, 0);
        assert_eq!(g.get("llama.block_count"), Some(&Value::U32(2)));
        let t = &g.tensors[2];
        assert_eq!(t.size, 34);
        let start = (g.data_offset + t.offset) as usize;
        assert_eq!(&b[start..start + 34], &[3u8; 34][..]);
        assert_eq!(g.data_end() as usize, start + 34);
    }

    #[test]
    fn every_prefix_is_truncated_or_invalid_never_panics() {
        let b = sample().build().unwrap();
        let g = parse(&b, None).unwrap();
        for n in 0..g.data_offset as usize - 1 {
            match parse(&b[..n], None) {
                Err(_) => {}
                // Only the padding may be missing.
                Ok(h) => assert!(n as u64 >= h.data_offset - 32),
            }
        }
    }

    #[test]
    fn custom_alignment_respected() {
        let b = sample().alignment(64).build().unwrap();
        let g = parse(&b, None).unwrap();
        assert_eq!(g.alignment, 64);
        assert!(g.tensors.iter().all(|t| t.offset % 64 == 0));
    }

    #[test]
    fn rejects_bad_alignment_duplicate_and_past_eof() {
        let b = sample().alignment(3).build();
        assert!(b.is_err());
        let b = GgufBuilder::new()
            .kv("a", Value::U8(1))
            .kv("a", Value::U8(2))
            .build()
            .unwrap();
        assert!(matches!(parse(&b, None), Err(GgufError::Invalid(_))));
        let b = sample().build().unwrap();
        let end = parse(&b, None).unwrap().data_end();
        assert!(parse(&b, Some(end)).is_ok());
        assert!(parse(&b, Some(end - 1)).is_err());
    }

    #[test]
    fn rejects_header_padding_past_end_of_file() {
        // Found by fuzzing: 0 tensors, header ends at 24, data section at 32.
        let mut b = GgufBuilder::new().build().unwrap();
        assert_eq!(b.len(), 32);
        b.truncate(31);
        assert!(parse(&b, Some(31)).is_err());
        assert!(parse(&b, None).is_ok());
    }

    #[test]
    fn rejects_shape_not_multiple_of_block() {
        let b = GgufBuilder::new()
            .tensor("x", GgmlType::Q4_0, &[16], vec![0; 9])
            .build()
            .unwrap();
        assert!(parse(&b, None).is_err());
    }

    #[test]
    fn nbytes_matches_ggml() {
        assert_eq!(
            GgmlType::Q4_K.nbytes(&[4096, 4096]),
            Some(4096 / 256 * 144 * 4096)
        );
        assert_eq!(GgmlType::F32.nbytes(&[3, 5, 7]), Some(3 * 5 * 7 * 4));
        assert_eq!(GgmlType::F32.nbytes(&[u64::MAX, 2]), None);
        assert_eq!(GgmlType::from_u32(4), None); // removed Q4_2
    }
}
