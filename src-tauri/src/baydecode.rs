//! 扇贝 apiv3 响应解码器 (bayDecode)。
//!
//! 部分接口 (`vocab_senses` / `vocab_examples` 等) 返回 `{"data": "<enc>"}`：
//! 1. `enc[0..4]` 作为 TinyMT 风格 32 位 PRNG 种子；
//! 2. 将 64 个 Base64 字符映射为 1~2 字符的 Base32 符号并构建扁平前缀树；
//! 3. 沿树遍历 `enc[4..]` 还原 Base64 字符串；
//! 4. Base64 解码得到 UTF-8 JSON。

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use serde_json::Value;
use std::fmt;

const BAY_SH0: u32 = 1;
const BAY_SH1: u32 = 10;
const BAY_SH8: u32 = 8;
const BAY_MASK: u32 = 0x7FFF_FFFF;
const MIN_LOOP: usize = 8;
const PRE_LOOP: usize = 8;
const VERSION: i64 = 1;
const MAX_SLOT_PROBE: usize = 4096;

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
const CNT: [usize; 6] = [1, 2, 2, 2, 2, 2];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BayDecodeError {
    InvalidVersion,
    TreeBuildFailed,
    UnexpectedToken,
    IncompleteToken,
    InvalidBase64,
}

impl fmt::Display for BayDecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidVersion => write!(f, "not a valid bayDecode payload"),
            Self::TreeBuildFailed => write!(f, "failed to construct bayDecode trie"),
            Self::UnexpectedToken => write!(f, "unexpected token during bayDecode trie walk"),
            Self::IncompleteToken => write!(f, "incomplete token at end of bayDecode payload"),
            Self::InvalidBase64 => write!(f, "decoded bayDecode stream is not valid base64"),
        }
    }
}

impl std::error::Error for BayDecodeError {}

struct BayRandom {
    status: [u32; 4],
    mat1: u32,
    mat2: u32,
    tmat: u32,
}

impl BayRandom {
    fn from_seed(sign: &str) -> Self {
        let mut status = [110u32; 4];
        for (slot, ch) in status.iter_mut().zip(sign.chars()) {
            *slot = ch as u32;
        }
        let mut rng = Self {
            status,
            mat1: status[1],
            mat2: status[2],
            tmat: status[3],
        };
        rng.init();
        rng
    }

    fn init(&mut self) {
        for idx in 0..(MIN_LOOP - 1) {
            let prev = self.status[idx & 3];
            let i1 = (idx + 1) & 3;
            let mix =
                (idx as u32 + 1).wrapping_add(1_812_433_253u32.wrapping_mul(prev ^ (prev >> 30)));
            self.status[i1] ^= mix;
        }
        if (self.status[0] & BAY_MASK) == 0
            && self.status[1] == 0
            && self.status[2] == 0
            && self.status[3] == 0
        {
            self.status = [66, 65, 89, 83];
        }
        for _ in 0..PRE_LOOP {
            self.next_state();
        }
    }

    fn next_state(&mut self) {
        let [s0, s1, s2, s3] = self.status;
        let mut y = s3;
        let mut x = (s0 & BAY_MASK) ^ (s1 ^ s2);
        x ^= x << BAY_SH0;
        y ^= (y >> BAY_SH0) ^ x;
        let mask = 0u32.wrapping_sub(y & 1);
        self.status = [
            s1,
            s2 ^ (mask & self.mat1),
            (x ^ (y << BAY_SH1)) ^ (mask & self.mat2),
            y,
        ];
    }

    fn generate(&mut self, maxv: u32) -> usize {
        self.next_state();
        let mut t0 = self.status[3];
        let t1 = self.status[0] ^ (self.status[2] >> BAY_SH8);
        t0 ^= t1;
        let mask = 0u32.wrapping_sub(t1 & 1);
        t0 ^= mask & self.tmat;
        (t0 % maxv) as usize
    }
}

#[derive(Clone, Copy)]
struct TrieNode {
    ch: u8,
    /// `0` 表示无子节点（根节点固定位于索引 0）。
    children: [u16; 32],
}

impl Default for TrieNode {
    fn default() -> Self {
        Self {
            ch: b'.',
            children: [0; 32],
        }
    }
}

#[inline]
fn char_idx(ch: char) -> i64 {
    let o = ch as i64;
    if o >= 65 {
        o - 65
    } else {
        o - 65 + 41
    }
}

#[inline]
fn b32_slot(byte: u8) -> Option<usize> {
    match byte {
        b'A'..=b'Z' => Some((byte - b'A') as usize),
        b'2'..=b'7' => Some((byte - b'2' + 26) as usize),
        _ => None,
    }
}

/// 校验前 4 位种子是否符合 bayDecode v1 校验和。
pub fn check_version(s: &str) -> bool {
    let mut chars = s.chars();
    let (Some(c0), Some(c1), Some(c2), Some(c3)) =
        (chars.next(), chars.next(), chars.next(), chars.next())
    else {
        return false;
    };
    let wi = char_idx(c0) * 32 + char_idx(c1);
    let x = char_idx(c2);
    let check = char_idx(c3);
    (wi * x + check).rem_euclid(32) <= VERSION
}

fn build_trie(seed: &str) -> Result<Vec<TrieNode>, BayDecodeError> {
    let mut rng = BayRandom::from_seed(seed);
    let mut nodes = Vec::with_capacity(96);
    nodes.push(TrieNode::default());

    for (i, &symbol) in B64.iter().enumerate() {
        let length = CNT[(i + 1) / 11];
        let mut ptr = 0usize;
        for _ in 0..length {
            let mut slot = rng.generate(32);
            let mut found = false;
            for _ in 0..MAX_SLOT_PROBE {
                let existing = nodes[ptr].children[slot] as usize;
                if existing != 0 && nodes[existing].ch != b'.' {
                    slot = rng.generate(32);
                    continue;
                }
                found = true;
                break;
            }
            if !found {
                return Err(BayDecodeError::TreeBuildFailed);
            }
            let existing = nodes[ptr].children[slot] as usize;
            if existing == 0 {
                let next_idx = nodes.len() as u16;
                nodes.push(TrieNode::default());
                nodes[ptr].children[slot] = next_idx;
                ptr = next_idx as usize;
            } else {
                ptr = existing;
            }
        }
        nodes[ptr].ch = symbol;
    }

    Ok(nodes)
}

/// 将 bayDecode 编码串还原为 UTF-8 JSON 文本。
pub fn decode(enc: &str) -> Result<String, BayDecodeError> {
    if !check_version(enc) {
        return Err(BayDecodeError::InvalidVersion);
    }
    let body_offset = enc.char_indices().nth(4).map_or(enc.len(), |(idx, _)| idx);
    let seed = &enc[..body_offset];
    let nodes = build_trie(seed)?;

    let bytes = &enc.as_bytes()[body_offset..];
    let mut b64 = Vec::with_capacity(bytes.len());
    let mut pos = 0usize;

    while pos < bytes.len() {
        if bytes[pos] == b'=' {
            b64.push(b'=');
            pos += 1;
            continue;
        }
        let mut ptr = 0usize;
        let start = pos;
        while pos < bytes.len() {
            let Some(slot) = b32_slot(bytes[pos]) else {
                break;
            };
            let next = nodes[ptr].children[slot] as usize;
            if next == 0 {
                break;
            }
            ptr = next;
            pos += 1;
        }
        if pos == start {
            return Err(BayDecodeError::UnexpectedToken);
        }
        if nodes[ptr].ch == b'.' {
            return Err(BayDecodeError::IncompleteToken);
        }
        b64.push(nodes[ptr].ch);
    }

    let raw = BASE64
        .decode(&b64)
        .map_err(|_| BayDecodeError::InvalidBase64)?;
    Ok(String::from_utf8_lossy(&raw).into_owned())
}

/// 若对象形如 `{"data": "<enc>"}`（键数 <= 3）则尝试解码为 JSON，否则原样返回。
pub fn maybe_decode(val: Value) -> Value {
    let enc = match val.as_object() {
        Some(map) if map.len() <= 3 => map.get("data").and_then(Value::as_str),
        _ => None,
    };
    let Some(enc) = enc else {
        return val;
    };
    match decode(enc).ok().and_then(|s| serde_json::from_str(&s).ok()) {
        Some(decoded) => decoded,
        None => val,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn matches_python_reference_vectors() {
        let cases = [
            ("ABC6YW3I254FM3IJXTVX624TOSPPYT=", r#"{"ok":true}"#),
            ("ABC6YW3I2U5JRHTNCJYW6LVCJTCQG==", r#"{"a":"xy"}"#),
            ("ABJXW47T6DTFSKL44IW4G6VV", r#"{"a":"x"}"#),
            (
                "ABC7F6OPRZ7CYZ7REGYEMXW35M5HSI4HTCYTC6EMBLTAYHGCY35YHTYSFQIVDYEMXW355KQ2K2HSPDRF6FN5KDMVF6SRSROPCY5KQ2K2HSPDDMVDTY352E35CY35YPDQIWRI4",
                r#"{"word":"collection","cn":"收藏品；收集","n":42}"#,
            ),
            (
                "ABJYBMZOGBBFCF6S3VSFC6VM44G5SZS3DFBMZOGXUDFXURP4KFC2GKKVHFCTZGDGTZXUVSPJ5SZVKLVFC7IGSZDBYT5LVNDHG6VDF6VGPJ5SZVKLVORXUVSVHDFH5VH52GRPVSDF2GRPVSORZO5NB7I6VVHLVORIRG4G5SZVKLVDFLVOWLVNDHGPJDZ7IDZS3DFF6VSZUX57IRGSTTZXURPST5SZVKLVDGNBLOTZDGFC6H2V52G6ALNNFKK6ARG",
                r#"{"objects":[{"vocabulary_id":"abc12","word":"sill","senses":[{"pos":"n.","definition_cn":"窗台"}]}]}"#,
            ),
        ];
        for (enc, expected) in cases {
            assert_eq!(decode(enc).unwrap(), expected);
        }
    }

    #[test]
    fn rejects_invalid_version_and_malformed_tokens_without_looping() {
        assert!(!check_version("ABC"));
        assert!(!check_version("ABCD"));
        assert!(!check_version("ZZZZ"));
        assert!(check_version("AAAA"));
        assert_eq!(decode("ABCDxxxx"), Err(BayDecodeError::InvalidVersion));
        assert_eq!(decode("ABC6!"), Err(BayDecodeError::UnexpectedToken));
        assert_eq!(decode("ABC69"), Err(BayDecodeError::UnexpectedToken));
        assert_eq!(decode("ABC6a"), Err(BayDecodeError::UnexpectedToken));
    }

    #[test]
    fn maybe_decode_passthrough_and_decode() {
        let plain = json!({"objects": [{"id": 1}]});
        assert_eq!(maybe_decode(plain.clone()), plain);

        let wrapped = json!({"data": "ABC6YW3I254FM3IJXTVX624TOSPPYT="});
        assert_eq!(maybe_decode(wrapped), json!({"ok": true}));

        let non_enc = json!({"data": "plain-text", "msg": "ok"});
        assert_eq!(maybe_decode(non_enc.clone()), non_enc);
    }
}
