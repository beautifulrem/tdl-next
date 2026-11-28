use std::collections::{BTreeMap, HashSet};
use std::fs::File;
use std::io::Read;
use std::path::Path;

use crate::error::StorageError;
use crate::fs_sec::reject_symlink_entry;

const MAGIC: u32 = 0xED0C_DAED;
const VERSION: u32 = 2;
const PAGE_HEADER_SIZE: usize = 16;
const BUCKET_HEADER_SIZE: usize = 16;
const META_SIZE: usize = 64;

const BRANCH_PAGE_FLAG: u16 = 0x01;
const LEAF_PAGE_FLAG: u16 = 0x02;
const META_PAGE_FLAG: u16 = 0x04;
const BUCKET_LEAF_FLAG: u32 = 0x01;

const MAX_BBOLT_FILE_BYTES: u64 = 256 * 1024 * 1024;
const MAX_TREE_DEPTH: usize = 64;

type KvPairs = Vec<(Vec<u8>, Vec<u8>)>;

/// Clean-room, zero-`unsafe` read-only parser for `go.etcd.io/bbolt` v2 database files.
#[derive(Debug, Clone)]
pub struct BboltReader {
    data: Vec<u8>,
    page_size: usize,
    total_pages: u64,
    root_pgid: u64,
}

#[derive(Debug, Clone, Copy)]
struct MetaPage {
    page_size: u32,
    root_pgid: u64,
    pgid_hwm: u64,
    txid: u64,
}

#[derive(Debug, Clone, Copy)]
struct PageHeader {
    id: u64,
    flags: u16,
    count: u16,
    overflow: u32,
}

impl BboltReader {
    /// Opens and validates a `bbolt` v2 database file, refusing symlinks and files exceeding 256 MiB.
    pub fn open(path: &Path) -> Result<Self, StorageError> {
        reject_symlink_entry(path)?;
        let meta = std::fs::symlink_metadata(path)?;
        if !meta.is_file() {
            return Err(StorageError::CorruptBbolt(format!(
                "'{}' is not a regular file",
                path.display()
            )));
        }
        if meta.len() > MAX_BBOLT_FILE_BYTES {
            return Err(StorageError::CorruptBbolt(format!(
                "bbolt file '{}' exceeds {} bytes",
                path.display(),
                MAX_BBOLT_FILE_BYTES
            )));
        }
        let file = File::open(path)?;
        let mut data = Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0));
        file.take(MAX_BBOLT_FILE_BYTES + 1).read_to_end(&mut data)?;
        Self::from_bytes(data)
    }

    /// Parses and validates an in-memory `bbolt` v2 database buffer.
    pub fn from_bytes(data: Vec<u8>) -> Result<Self, StorageError> {
        if data.len() < 2 * 1024 {
            return Err(StorageError::CorruptBbolt(
                "file smaller than minimum two 1 KiB pages".to_string(),
            ));
        }

        let m0 = parse_meta_at(&data, 0);
        let mut candidates: Vec<MetaPage> = Vec::new();
        if let Ok(meta0) = m0 {
            let ps = meta0.page_size as usize;
            candidates.push(meta0);
            if let Ok(meta1) = parse_meta_at(&data, ps)
                && meta1.page_size == meta0.page_size
            {
                candidates.push(meta1);
            }
        } else {
            // Probe candidate page sizes `1024 << i` for meta1 recovery if meta0 is torn.
            for i in 0u32..=14 {
                let offset = 1024usize << i;
                if offset + PAGE_HEADER_SIZE + META_SIZE > data.len() {
                    break;
                }
                if let Ok(meta1) = parse_meta_at(&data, offset)
                    && meta1.page_size as usize == offset
                {
                    candidates.push(meta1);
                    break;
                }
            }
        }

        let best = candidates
            .into_iter()
            .max_by_key(|m| m.txid)
            .ok_or_else(|| {
                StorageError::CorruptBbolt("no valid bbolt meta page found".to_string())
            })?;

        Ok(Self {
            data,
            page_size: best.page_size as usize,
            total_pages: best.pgid_hwm,
            root_pgid: best.root_pgid,
        })
    }

    /// Returns the detected page size in bytes (e.g. `4096` or `16384`).
    pub fn page_size(&self) -> usize {
        self.page_size
    }

    /// Extracts all top-level buckets and their `(key, value)` entries.
    pub fn read_all_buckets(
        &self,
    ) -> Result<BTreeMap<String, BTreeMap<String, Vec<u8>>>, StorageError> {
        let mut visited = HashSet::new();
        let mut root_buckets = Vec::new();
        let mut remaining_budget = usize::try_from(MAX_BBOLT_FILE_BYTES).unwrap_or(usize::MAX);
        self.collect_root_buckets(
            self.root_pgid,
            0,
            &mut visited,
            &mut remaining_budget,
            &mut root_buckets,
        )?;

        let mut out = BTreeMap::new();
        for (bucket_name_bytes, bucket_val) in root_buckets {
            let bucket_name = String::from_utf8(bucket_name_bytes).map_err(|_| {
                StorageError::CorruptBbolt("non-UTF-8 top-level bucket name".to_string())
            })?;
            let entries = self.read_bucket_payload(&bucket_val, &mut remaining_budget)?;
            let mut map = BTreeMap::new();
            for (k, v) in entries {
                let key_str = String::from_utf8(k).map_err(|_| {
                    StorageError::CorruptBbolt(format!(
                        "non-UTF-8 key inside bucket '{bucket_name}'"
                    ))
                })?;
                map.insert(key_str, v);
            }
            out.insert(bucket_name, map);
        }
        Ok(out)
    }

    fn page_span(&self, pgid: u64) -> Result<&[u8], StorageError> {
        if pgid < 2 || pgid >= self.total_pages {
            return Err(StorageError::CorruptBbolt(format!(
                "page id {pgid} out of bounds (total_pages={})",
                self.total_pages
            )));
        }
        let start = usize::try_from(pgid)
            .ok()
            .and_then(|p| p.checked_mul(self.page_size))
            .ok_or_else(|| StorageError::CorruptBbolt("page offset overflow".to_string()))?;
        let hdr_end = start
            .checked_add(PAGE_HEADER_SIZE)
            .ok_or_else(|| StorageError::CorruptBbolt("page header offset overflow".to_string()))?;
        if hdr_end > self.data.len() {
            return Err(StorageError::CorruptBbolt(format!("page {pgid} truncated")));
        }
        let hdr = parse_page_header(&self.data[start..hdr_end])?;
        if hdr.id != pgid {
            return Err(StorageError::CorruptBbolt(format!(
                "page id mismatch: expected {pgid}, got {}",
                hdr.id
            )));
        }
        let span_pages = 1u64
            .checked_add(u64::from(hdr.overflow))
            .ok_or_else(|| StorageError::CorruptBbolt("overflow count overflow".to_string()))?;
        if pgid
            .checked_add(span_pages)
            .is_none_or(|end| end > self.total_pages)
        {
            return Err(StorageError::CorruptBbolt(format!(
                "page {pgid} overflow span exceeds total_pages {}",
                self.total_pages
            )));
        }
        let byte_len = usize::try_from(span_pages)
            .ok()
            .and_then(|n| n.checked_mul(self.page_size))
            .ok_or_else(|| StorageError::CorruptBbolt("page span bytes overflow".to_string()))?;
        let end = start
            .checked_add(byte_len)
            .ok_or_else(|| StorageError::CorruptBbolt("page end overflow".to_string()))?;
        self.data.get(start..end).ok_or_else(|| {
            StorageError::CorruptBbolt(format!("page {pgid} span exceeds file length"))
        })
    }

    fn collect_root_buckets(
        &self,
        pgid: u64,
        depth: usize,
        visited: &mut HashSet<u64>,
        remaining_budget: &mut usize,
        out: &mut Vec<(Vec<u8>, Vec<u8>)>,
    ) -> Result<(), StorageError> {
        if depth > MAX_TREE_DEPTH {
            return Err(StorageError::CorruptBbolt(
                "bbolt B+tree exceeded maximum depth".to_string(),
            ));
        }
        if !visited.insert(pgid) {
            return Err(StorageError::CorruptBbolt(format!(
                "cycle detected at bbolt page {pgid}"
            )));
        }
        let span = self.page_span(pgid)?;
        let hdr = parse_page_header(&span[..PAGE_HEADER_SIZE])?;

        if (hdr.flags & BRANCH_PAGE_FLAG) != 0 {
            let children = parse_branch_children(span, hdr.count)?;
            for child_pgid in children {
                self.collect_root_buckets(child_pgid, depth + 1, visited, remaining_budget, out)?;
            }
            return Ok(());
        }
        if (hdr.flags & LEAF_PAGE_FLAG) != 0 {
            for elem in parse_leaf_elements(span, hdr.count, remaining_budget)? {
                if (elem.flags & BUCKET_LEAF_FLAG) != 0 {
                    out.push((elem.key, elem.value));
                }
            }
            return Ok(());
        }
        Err(StorageError::CorruptBbolt(format!(
            "unexpected page flags {:#x} at root tree page {pgid}",
            hdr.flags
        )))
    }

    fn read_bucket_payload(
        &self,
        bucket_val: &[u8],
        remaining_budget: &mut usize,
    ) -> Result<KvPairs, StorageError> {
        if bucket_val.len() < BUCKET_HEADER_SIZE {
            return Err(StorageError::CorruptBbolt(
                "bucket value shorter than 16-byte bucket header".to_string(),
            ));
        }
        let root_pgid = read_u64_le(&bucket_val[0..8]);
        let mut entries = Vec::new();
        if root_pgid == 0 {
            // Inline sub-bucket: embedded leaf page starts immediately after 16-byte bucket header.
            let inline_page = &bucket_val[BUCKET_HEADER_SIZE..];
            if inline_page.len() < PAGE_HEADER_SIZE {
                return Err(StorageError::CorruptBbolt(
                    "inline bucket shorter than page header".to_string(),
                ));
            }
            let hdr = parse_page_header(&inline_page[..PAGE_HEADER_SIZE])?;
            if hdr.id != 0 || hdr.flags != LEAF_PAGE_FLAG || hdr.overflow != 0 {
                return Err(StorageError::CorruptBbolt(format!(
                    "invalid inline bucket page header: id={}, flags={:#x}, overflow={}",
                    hdr.id, hdr.flags, hdr.overflow
                )));
            }
            for elem in parse_leaf_elements(inline_page, hdr.count, remaining_budget)? {
                if (elem.flags & BUCKET_LEAF_FLAG) == 0 {
                    entries.push((elem.key, elem.value));
                }
            }
        } else {
            let mut visited = HashSet::new();
            self.collect_leaf_kv(root_pgid, 0, &mut visited, remaining_budget, &mut entries)?;
        }
        Ok(entries)
    }

    fn collect_leaf_kv(
        &self,
        pgid: u64,
        depth: usize,
        visited: &mut HashSet<u64>,
        remaining_budget: &mut usize,
        out: &mut Vec<(Vec<u8>, Vec<u8>)>,
    ) -> Result<(), StorageError> {
        if depth > MAX_TREE_DEPTH {
            return Err(StorageError::CorruptBbolt(
                "bbolt B+tree exceeded maximum depth".to_string(),
            ));
        }
        if !visited.insert(pgid) {
            return Err(StorageError::CorruptBbolt(format!(
                "cycle detected at bbolt page {pgid}"
            )));
        }
        let span = self.page_span(pgid)?;
        let hdr = parse_page_header(&span[..PAGE_HEADER_SIZE])?;
        if (hdr.flags & BRANCH_PAGE_FLAG) != 0 {
            let children = parse_branch_children(span, hdr.count)?;
            for child_pgid in children {
                self.collect_leaf_kv(child_pgid, depth + 1, visited, remaining_budget, out)?;
            }
            return Ok(());
        }
        if (hdr.flags & LEAF_PAGE_FLAG) != 0 {
            for elem in parse_leaf_elements(span, hdr.count, remaining_budget)? {
                if (elem.flags & BUCKET_LEAF_FLAG) == 0 {
                    out.push((elem.key, elem.value));
                }
            }
            return Ok(());
        }
        Err(StorageError::CorruptBbolt(format!(
            "unexpected page flags {:#x} at page {pgid}",
            hdr.flags
        )))
    }
}

struct LeafElem {
    flags: u32,
    key: Vec<u8>,
    value: Vec<u8>,
}

fn parse_meta_at(data: &[u8], offset: usize) -> Result<MetaPage, StorageError> {
    let hdr_end = offset
        .checked_add(PAGE_HEADER_SIZE)
        .ok_or_else(|| StorageError::CorruptBbolt("meta header overflow".to_string()))?;
    let meta_end = hdr_end
        .checked_add(META_SIZE)
        .ok_or_else(|| StorageError::CorruptBbolt("meta payload overflow".to_string()))?;
    if meta_end > data.len() {
        return Err(StorageError::CorruptBbolt(
            "meta page truncated".to_string(),
        ));
    }
    let hdr = parse_page_header(&data[offset..hdr_end])?;
    if (hdr.flags & META_PAGE_FLAG) == 0 {
        return Err(StorageError::CorruptBbolt(
            "meta page missing META flag".to_string(),
        ));
    }
    let meta = &data[hdr_end..meta_end];
    let magic = read_u32_le(&meta[0..4]);
    let version = read_u32_le(&meta[4..8]);
    let page_size = read_u32_le(&meta[8..12]);
    let root_pgid = read_u64_le(&meta[16..24]);
    let pgid_hwm = read_u64_le(&meta[40..48]);
    let txid = read_u64_le(&meta[48..56]);
    let checksum = read_u64_le(&meta[56..64]);

    if magic != MAGIC || version != VERSION {
        return Err(StorageError::CorruptBbolt(format!(
            "invalid bbolt magic={magic:#x} version={version}"
        )));
    }
    if !(1024..=16_777_216).contains(&page_size) || !page_size.is_power_of_two() {
        return Err(StorageError::CorruptBbolt(format!(
            "invalid bbolt page_size={page_size}"
        )));
    }
    let expected_sum = fnv1a_64(&meta[0..56]);
    if checksum != expected_sum {
        return Err(StorageError::CorruptBbolt(
            "bbolt meta checksum mismatch".to_string(),
        ));
    }
    let required_bytes = u64::from(page_size)
        .checked_mul(pgid_hwm)
        .ok_or_else(|| StorageError::CorruptBbolt("pgid * page_size overflow".to_string()))?;
    if required_bytes > data.len() as u64 {
        return Err(StorageError::CorruptBbolt(
            "bbolt pgid high-water mark exceeds file size".to_string(),
        ));
    }
    if root_pgid < 2 || root_pgid >= pgid_hwm {
        return Err(StorageError::CorruptBbolt(format!(
            "invalid bbolt root_pgid={root_pgid} (hwm={pgid_hwm})"
        )));
    }
    Ok(MetaPage {
        page_size,
        root_pgid,
        pgid_hwm,
        txid,
    })
}

fn parse_page_header(bytes: &[u8]) -> Result<PageHeader, StorageError> {
    if bytes.len() < PAGE_HEADER_SIZE {
        return Err(StorageError::CorruptBbolt(
            "truncated page header".to_string(),
        ));
    }
    Ok(PageHeader {
        id: read_u64_le(&bytes[0..8]),
        flags: read_u16_le(&bytes[8..10]),
        count: read_u16_le(&bytes[10..12]),
        overflow: read_u32_le(&bytes[12..16]),
    })
}

fn parse_branch_children(span: &[u8], count: u16) -> Result<Vec<u64>, StorageError> {
    let n = usize::from(count);
    let table_end = PAGE_HEADER_SIZE
        .checked_add(n.checked_mul(16).ok_or_else(|| {
            StorageError::CorruptBbolt("branch element table overflow".to_string())
        })?)
        .ok_or_else(|| StorageError::CorruptBbolt("branch table end overflow".to_string()))?;
    if table_end > span.len() {
        return Err(StorageError::CorruptBbolt(
            "branch element table exceeds page span".to_string(),
        ));
    }
    let mut children = Vec::with_capacity(n);
    for i in 0..n {
        let elem_off = PAGE_HEADER_SIZE + i * 16;
        let pgid = read_u64_le(&span[elem_off + 8..elem_off + 16]);
        children.push(pgid);
    }
    Ok(children)
}

fn parse_leaf_elements(
    span: &[u8],
    count: u16,
    remaining_budget: &mut usize,
) -> Result<Vec<LeafElem>, StorageError> {
    let n = usize::from(count);
    let table_end =
        PAGE_HEADER_SIZE
            .checked_add(n.checked_mul(16).ok_or_else(|| {
                StorageError::CorruptBbolt("leaf element table overflow".to_string())
            })?)
            .ok_or_else(|| StorageError::CorruptBbolt("leaf table end overflow".to_string()))?;
    if table_end > span.len() {
        return Err(StorageError::CorruptBbolt(
            "leaf element table exceeds page span".to_string(),
        ));
    }
    let page_data_len = span.len() - table_end;
    let mut page_payload_bytes: usize = 0;
    let mut elems = Vec::with_capacity(n);
    for i in 0..n {
        let elem_off = PAGE_HEADER_SIZE + i * 16;
        let flags = read_u32_le(&span[elem_off..elem_off + 4]);
        let pos = usize::try_from(read_u32_le(&span[elem_off + 4..elem_off + 8]))
            .map_err(|_| StorageError::CorruptBbolt("leaf pos overflow".to_string()))?;
        let ksize = usize::try_from(read_u32_le(&span[elem_off + 8..elem_off + 12]))
            .map_err(|_| StorageError::CorruptBbolt("leaf ksize overflow".to_string()))?;
        let vsize = usize::try_from(read_u32_le(&span[elem_off + 12..elem_off + 16]))
            .map_err(|_| StorageError::CorruptBbolt("leaf vsize overflow".to_string()))?;

        let key_start = elem_off
            .checked_add(pos)
            .ok_or_else(|| StorageError::CorruptBbolt("leaf key_start overflow".to_string()))?;
        if key_start < table_end {
            return Err(StorageError::CorruptBbolt(
                "leaf element payload overlaps element header table".to_string(),
            ));
        }
        let key_end = key_start
            .checked_add(ksize)
            .ok_or_else(|| StorageError::CorruptBbolt("leaf key_end overflow".to_string()))?;
        let val_end = key_end
            .checked_add(vsize)
            .ok_or_else(|| StorageError::CorruptBbolt("leaf val_end overflow".to_string()))?;

        if val_end > span.len() {
            return Err(StorageError::CorruptBbolt(
                "leaf element payload exceeds page span".to_string(),
            ));
        }

        let elem_bytes = ksize
            .checked_add(vsize)
            .ok_or_else(|| StorageError::CorruptBbolt("leaf element size overflow".to_string()))?;
        page_payload_bytes = page_payload_bytes.checked_add(elem_bytes).ok_or_else(|| {
            StorageError::CorruptBbolt("leaf page payload size overflow".to_string())
        })?;
        if page_payload_bytes > page_data_len {
            return Err(StorageError::CorruptBbolt(
                "leaf element payloads exceed page data area (overlapping elements)".to_string(),
            ));
        }
        *remaining_budget = remaining_budget.checked_sub(elem_bytes).ok_or_else(|| {
            StorageError::CorruptBbolt("bbolt total payload allocation budget exceeded".to_string())
        })?;

        elems.push(LeafElem {
            flags,
            key: span[key_start..key_end].to_vec(),
            value: span[key_end..val_end].to_vec(),
        });
    }
    Ok(elems)
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

fn read_u16_le(b: &[u8]) -> u16 {
    let mut arr = [0u8; 2];
    arr.copy_from_slice(&b[..2]);
    u16::from_le_bytes(arr)
}

fn read_u32_le(b: &[u8]) -> u32 {
    let mut arr = [0u8; 4];
    arr.copy_from_slice(&b[..4]);
    u32::from_le_bytes(arr)
}

fn read_u64_le(b: &[u8]) -> u64 {
    let mut arr = [0u8; 8];
    arr.copy_from_slice(&b[..8]);
    u64::from_le_bytes(arr)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_u16_le(buf: &mut [u8], val: u16) {
        buf[..2].copy_from_slice(&val.to_le_bytes());
    }

    fn write_u32_le(buf: &mut [u8], val: u32) {
        buf[..4].copy_from_slice(&val.to_le_bytes());
    }

    fn write_u64_le(buf: &mut [u8], val: u64) {
        buf[..8].copy_from_slice(&val.to_le_bytes());
    }

    fn write_meta_page(
        page: &mut [u8],
        pgid: u64,
        page_size: u32,
        root_pgid: u64,
        pgid_hwm: u64,
        txid: u64,
    ) {
        write_u64_le(&mut page[0..8], pgid);
        write_u16_le(&mut page[8..10], META_PAGE_FLAG);
        write_u16_le(&mut page[10..12], 0);
        write_u32_le(&mut page[12..16], 0);

        let m = &mut page[16..80];
        write_u32_le(&mut m[0..4], MAGIC);
        write_u32_le(&mut m[4..8], VERSION);
        write_u32_le(&mut m[8..12], page_size);
        write_u32_le(&mut m[12..16], 0);
        write_u64_le(&mut m[16..24], root_pgid);
        write_u64_le(&mut m[24..32], 0);
        write_u64_le(&mut m[32..40], 2);
        write_u64_le(&mut m[40..48], pgid_hwm);
        write_u64_le(&mut m[48..56], txid);
        let csum = fnv1a_64(&m[0..56]);
        write_u64_le(&mut m[56..64], csum);
    }

    fn build_inline_4k_bbolt(bucket_name: &[u8], key: &[u8], val: &[u8]) -> Vec<u8> {
        let ps = 4096usize;
        let mut buf = vec![0u8; ps * 4];
        write_meta_page(&mut buf[0..ps], 0, 4096, 3, 4, 1);
        write_meta_page(&mut buf[ps..ps * 2], 1, 4096, 3, 4, 2);

        // Page 3: root leaf page holding 1 inline sub-bucket
        let root = &mut buf[ps * 3..ps * 4];
        write_u64_le(&mut root[0..8], 3);
        write_u16_le(&mut root[8..10], LEAF_PAGE_FLAG);
        write_u16_le(&mut root[10..12], 1);
        write_u32_le(&mut root[12..16], 0);

        let elem_off = 16usize;
        let key_off = 32usize;
        let inline_val_len = 16 + 16 + 16 + key.len() + val.len();
        write_u32_le(&mut root[elem_off..elem_off + 4], BUCKET_LEAF_FLAG);
        write_u32_le(
            &mut root[elem_off + 4..elem_off + 8],
            (key_off - elem_off) as u32,
        );
        write_u32_le(
            &mut root[elem_off + 8..elem_off + 12],
            bucket_name.len() as u32,
        );
        write_u32_le(
            &mut root[elem_off + 12..elem_off + 16],
            inline_val_len as u32,
        );

        root[key_off..key_off + bucket_name.len()].copy_from_slice(bucket_name);
        let bval_off = key_off + bucket_name.len();
        // Bucket header (root = 0 -> inline)
        write_u64_le(&mut root[bval_off..bval_off + 8], 0);
        write_u64_le(&mut root[bval_off + 8..bval_off + 16], 1);

        // Inline leaf page inside bval[16..]
        let ip = &mut root[bval_off + 16..bval_off + inline_val_len];
        write_u64_le(&mut ip[0..8], 0);
        write_u16_le(&mut ip[8..10], LEAF_PAGE_FLAG);
        write_u16_le(&mut ip[10..12], 1);
        write_u32_le(&mut ip[12..16], 0);

        let ie = 16usize;
        let ik = 32usize;
        write_u32_le(&mut ip[ie..ie + 4], 0);
        write_u32_le(&mut ip[ie + 4..ie + 8], (ik - ie) as u32);
        write_u32_le(&mut ip[ie + 8..ie + 12], key.len() as u32);
        write_u32_le(&mut ip[ie + 12..ie + 16], val.len() as u32);
        ip[ik..ik + key.len()].copy_from_slice(key);
        ip[ik + key.len()..ik + key.len() + val.len()].copy_from_slice(val);

        buf
    }

    #[test]
    fn parses_4k_bbolt_with_inline_bucket_and_torn_meta0_fallback() {
        let mut img = build_inline_4k_bbolt(b"default", b"app", b"desktop");
        let reader = BboltReader::from_bytes(img.clone()).expect("parse 4k inline");
        assert_eq!(reader.page_size(), 4096);
        let buckets = reader.read_all_buckets().expect("read buckets");
        assert_eq!(buckets["default"]["app"], b"desktop");

        // Corrupt meta0 checksum: meta1 recovery (at 4096) must still succeed!
        img[16 + 56] ^= 0xFF;
        let recovered = BboltReader::from_bytes(img).expect("meta1 fallback");
        let buckets2 = recovered.read_all_buckets().expect("read buckets 2");
        assert_eq!(buckets2["default"]["app"], b"desktop");
    }

    #[test]
    fn rejects_cyclic_branch_page() {
        let ps = 4096usize;
        let mut buf = vec![0u8; ps * 4];
        write_meta_page(&mut buf[0..ps], 0, 4096, 3, 4, 1);
        write_meta_page(&mut buf[ps..ps * 2], 1, 4096, 3, 4, 2);

        // Page 3: branch page pointing to itself (pgid = 3)
        let root = &mut buf[ps * 3..ps * 4];
        write_u64_le(&mut root[0..8], 3);
        write_u16_le(&mut root[8..10], BRANCH_PAGE_FLAG);
        write_u16_le(&mut root[10..12], 1);
        write_u32_le(&mut root[12..16], 0);
        write_u32_le(&mut root[16..20], 16);
        write_u32_le(&mut root[20..24], 0);
        write_u64_le(&mut root[24..32], 3);

        let reader = BboltReader::from_bytes(buf).expect("parse header");
        let err = reader
            .read_all_buckets()
            .expect_err("cycle must be rejected");
        assert!(matches!(err, StorageError::CorruptBbolt(_)));
    }
}
