//! Self-contained appended binary asset bundle (`DPETPK01`) for the All-in-One executable.
//!
//! Layout appended after the ELF executable:
//!   [ ELF executable bytes (0 .. payload_start) ]
//!   [ Raw asset payload bytes (payload_start .. index_offset) ]
//!   [ UTF-8 JSON BundleIndex (index_offset .. index_offset + index_len) ]
//!   [ 32-byte Footer: payload_start(u64 LE) | index_offset(u64 LE) | index_len(u64 LE) | b"DPETPK01" ]
//!
//! By default, `pack_bundle` packs each pet's `<pet>/media/anim/*.webp` directly without
//! decoding or lossless re-encoding (~1.8 GiB for all 10 pets, packed in a few seconds).
//! At runtime, individual WebP sheets are read lazily via `pread` and cropped in memory
//! on the background decode thread. Passing `use_optimized = true` packs pre-cropped
//! `<pet>/media/optimized/*.webp` + `*.json` instead.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{FileExt, PermissionsExt};
use std::path::{Path, PathBuf};

const FOOTER_MAGIC: &[u8; 8] = b"DPETPK01";
const FOOTER_SIZE: u64 = 32;
const BUNDLE_VERSION: u32 = 1;
const MAX_INDEX_LEN: u64 = 64 * 1024 * 1024;
const COPY_BUF_LEN: usize = 256 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SliceRef {
    pub offset: u64,
    pub len: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnimEntry {
    pub webp: SliceRef,
    /// `None` for direct `media/anim/*.webp` bundles (cropped in RAM on decode);
    /// `Some` for pre-cropped `media/optimized/*.webp` + `*.json` bundles.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub json: Option<SliceRef>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PetBundleEntry {
    pub assets_json: Option<SliceRef>,
    pub anims: BTreeMap<String, AnimEntry>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BundleIndex {
    pub version: u32,
    pub pets: BTreeMap<String, PetBundleEntry>,
}

#[derive(Clone, Debug)]
pub struct AssetBundle {
    pub path: PathBuf,
    pub payload_start: u64,
    pub file_len: u64,
    pub index: BundleIndex,
}

#[derive(Clone, Debug, Serialize)]
pub struct PetPackSummary {
    pub pet: String,
    pub mode: String,
    pub anim_count: usize,
    pub payload_bytes: u64,
    pub has_assets_json: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct PackSummary {
    pub output_path: PathBuf,
    pub base_exe_bytes: u64,
    pub payload_bytes: u64,
    pub index_bytes: u64,
    pub total_bytes: u64,
    pub pets: Vec<PetPackSummary>,
}

#[derive(Clone, Debug, Serialize)]
pub struct BundleInfo {
    pub executable: PathBuf,
    pub bundled: bool,
    pub base_exe_bytes: u64,
    pub payload_bytes: u64,
    pub total_bytes: u64,
    pub pets: Vec<PetPackSummary>,
}

struct Footer {
    payload_start: u64,
    index_offset: u64,
    index_len: u64,
}

fn read_footer(file: &File, file_len: u64) -> Result<Option<Footer>, String> {
    if file_len < FOOTER_SIZE {
        return Ok(None);
    }
    let mut raw = [0u8; FOOTER_SIZE as usize];
    file.read_exact_at(&mut raw, file_len - FOOTER_SIZE)
        .map_err(|e| format!("read bundle footer: {e}"))?;
    if &raw[24..32] != FOOTER_MAGIC {
        return Ok(None);
    }
    let payload_start = u64::from_le_bytes(raw[0..8].try_into().unwrap());
    let index_offset = u64::from_le_bytes(raw[8..16].try_into().unwrap());
    let index_len = u64::from_le_bytes(raw[16..24].try_into().unwrap());
    let trailer_start = file_len - FOOTER_SIZE;
    if payload_start > index_offset
        || index_len == 0
        || index_len > MAX_INDEX_LEN
        || index_offset
            .checked_add(index_len)
            .is_none_or(|end| end != trailer_start)
    {
        return Err("corrupt asset bundle footer offsets".into());
    }
    Ok(Some(Footer {
        payload_start,
        index_offset,
        index_len,
    }))
}

fn validate_slice(s: SliceRef, payload_start: u64, index_offset: u64) -> Result<(), String> {
    let end = s
        .offset
        .checked_add(s.len)
        .ok_or("bundle slice offset overflow")?;
    if s.offset < payload_start || end > index_offset {
        return Err(format!(
            "bundle slice [{}..{}] out of payload range [{}..{}]",
            s.offset, end, payload_start, index_offset
        ));
    }
    Ok(())
}

impl AssetBundle {
    pub fn open_current_exe() -> Result<Option<Self>, String> {
        let exe = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
        Self::open(&exe)
    }

    pub fn open(path: &Path) -> Result<Option<Self>, String> {
        let file = File::open(path).map_err(|e| format!("open {}: {e}", path.display()))?;
        let file_len = file
            .metadata()
            .map_err(|e| format!("stat {}: {e}", path.display()))?
            .len();
        let Some(footer) = read_footer(&file, file_len)? else {
            return Ok(None);
        };
        let mut idx_bytes = vec![0u8; footer.index_len as usize];
        file.read_exact_at(&mut idx_bytes, footer.index_offset)
            .map_err(|e| format!("read bundle index: {e}"))?;
        let index: BundleIndex =
            serde_json::from_slice(&idx_bytes).map_err(|e| format!("parse bundle index: {e}"))?;
        if index.version != BUNDLE_VERSION {
            return Err(format!(
                "unsupported bundle version {} (expected {BUNDLE_VERSION})",
                index.version
            ));
        }
        for (pet_name, entry) in &index.pets {
            if let Some(aj) = entry.assets_json {
                validate_slice(aj, footer.payload_start, footer.index_offset)
                    .map_err(|e| format!("{pet_name} ASSETS.json: {e}"))?;
            }
            for (anim_name, anim) in &entry.anims {
                if let Some(json_slice) = anim.json {
                    validate_slice(json_slice, footer.payload_start, footer.index_offset)
                        .map_err(|e| format!("{pet_name}/{anim_name}.json: {e}"))?;
                }
                validate_slice(anim.webp, footer.payload_start, footer.index_offset)
                    .map_err(|e| format!("{pet_name}/{anim_name}.webp: {e}"))?;
            }
        }
        Ok(Some(Self {
            path: path.to_path_buf(),
            payload_start: footer.payload_start,
            file_len,
            index,
        }))
    }

    pub fn has_pet(&self, pet: &str) -> bool {
        self.index.pets.contains_key(pet)
    }

    pub fn summary(&self) -> BundleInfo {
        let mut pets = Vec::with_capacity(self.index.pets.len());
        for (name, entry) in &self.index.pets {
            let mut payload_bytes = entry.assets_json.map_or(0, |s| s.len);
            let mut has_json = false;
            for anim in entry.anims.values() {
                if let Some(j) = anim.json {
                    payload_bytes += j.len;
                    has_json = true;
                }
                payload_bytes += anim.webp.len;
            }
            pets.push(PetPackSummary {
                pet: name.clone(),
                mode: if has_json { "optimized" } else { "raw" }.to_owned(),
                anim_count: entry.anims.len(),
                payload_bytes,
                has_assets_json: entry.assets_json.is_some(),
            });
        }
        BundleInfo {
            executable: self.path.clone(),
            bundled: true,
            base_exe_bytes: self.payload_start,
            payload_bytes: self.file_len.saturating_sub(self.payload_start),
            total_bytes: self.file_len,
            pets,
        }
    }

    pub fn load_sheet(&self, pet: &str, budget_mib: usize) -> Result<Option<crate::gfx::Sheet>, String> {
        let Some(entry) = self.index.pets.get(pet) else {
            return Ok(None);
        };
        let file = File::open(&self.path)
            .map_err(|e| format!("open bundle {}: {e}", self.path.display()))?;

        let assets_json = match entry.assets_json {
            Some(slice) => {
                let mut buf = vec![0u8; slice.len as usize];
                file.read_exact_at(&mut buf, slice.offset)
                    .map_err(|e| format!("read bundled {pet}/ASSETS.json: {e}"))?;
                Some(buf)
            }
            None => None,
        };

        let mut meta_entries = Vec::with_capacity(entry.anims.len());
        let mut webp_slices: HashMap<String, SliceRef> = HashMap::with_capacity(entry.anims.len());
        for (anim_name, anim) in &entry.anims {
            let json_opt = match anim.json {
                Some(slice) => {
                    let mut json_buf = vec![0u8; slice.len as usize];
                    file.read_exact_at(&mut json_buf, slice.offset)
                        .map_err(|e| format!("read bundled {pet}/{anim_name}.json: {e}"))?;
                    Some(json_buf)
                }
                None => None,
            };
            meta_entries.push((anim_name.clone(), json_opt));
            webp_slices.insert(anim_name.clone(), anim.webp);
        }

        let pet_owned = pet.to_owned();
        let sheet = crate::gfx::Sheet::load_with_entries(
            meta_entries,
            assets_json,
            budget_mib,
            move |anim_name| {
                let Some(&slice) = webp_slices.get(anim_name) else {
                    return Err(format!(
                        "{anim_name}: missing from bundled assets for {pet_owned}"
                    ));
                };
                let mut buf = vec![0u8; slice.len as usize];
                file.read_exact_at(&mut buf, slice.offset)
                    .map_err(|e| format!("read bundled {pet_owned}/{anim_name}.webp: {e}"))?;
                Ok(buf)
            },
        )?;
        Ok(Some(sheet))
    }
}

fn copy_exact_stream<R: Read, W: Write>(
    reader: &mut R,
    writer: &mut W,
    mut remaining: u64,
    buf: &mut [u8],
) -> Result<(), String> {
    while remaining > 0 {
        let to_read = (remaining as usize).min(buf.len());
        let n = reader
            .read(&mut buf[..to_read])
            .map_err(|e| format!("read stream: {e}"))?;
        if n == 0 {
            return Err("unexpected EOF while copying base executable".into());
        }
        writer
            .write_all(&buf[..n])
            .map_err(|e| format!("write stream: {e}"))?;
        remaining -= n as u64;
    }
    Ok(())
}

fn append_file<W: Write>(
    src: &Path,
    writer: &mut W,
    cursor: &mut u64,
    buf: &mut [u8],
) -> Result<SliceRef, String> {
    let mut file = File::open(src).map_err(|e| format!("open {}: {e}", src.display()))?;
    let start = *cursor;
    let mut written = 0u64;
    loop {
        let n = file
            .read(buf)
            .map_err(|e| format!("read {}: {e}", src.display()))?;
        if n == 0 {
            break;
        }
        writer
            .write_all(&buf[..n])
            .map_err(|e| format!("write bundle payload: {e}"))?;
        written += n as u64;
    }
    *cursor += written;
    Ok(SliceRef {
        offset: start,
        len: written,
    })
}

/// Packs `pets`' animation WebP files (and optional `ASSETS.json`) onto `base_exe`
/// and writes the resulting self-contained All-in-One binary to `output`.
///
/// When `use_optimized` is `false` (default), packs `<root>/<pet>/media/anim/*.webp`
/// directly with zero decoding/re-encoding. When `true`, packs pre-cropped
/// `<root>/<pet>/media/optimized/*.webp` + `*.json`.
pub fn pack_bundle(
    base_exe: &Path,
    output: &Path,
    root_dir: &Path,
    pets: &[String],
    use_optimized: bool,
) -> Result<PackSummary, String> {
    if pets.is_empty() {
        return Err("no pets selected to pack".into());
    }

    struct PetFiles {
        name: String,
        mode: &'static str,
        assets_json: Option<PathBuf>,
        anims: Vec<(String, PathBuf, Option<PathBuf>)>,
    }

    let mut plan = Vec::with_capacity(pets.len());
    for pet in pets {
        let media_dir = root_dir.join(pet).join("media");
        let src_dir = if use_optimized {
            media_dir.join("optimized")
        } else {
            media_dir.join("anim")
        };
        if !src_dir.is_dir() {
            return Err(format!(
                "missing assets directory for {pet}: {}",
                src_dir.display()
            ));
        }
        let mut anim_names = Vec::new();
        for entry in std::fs::read_dir(&src_dir)
            .map_err(|e| format!("read {}: {e}", src_dir.display()))?
        {
            let path = entry.map_err(|e| e.to_string())?.path();
            if path.extension().is_some_and(|e| e == "webp") {
                let stem = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .ok_or_else(|| format!("non-UTF8 filename: {}", path.display()))?
                    .to_owned();
                anim_names.push(stem);
            }
        }
        anim_names.sort();
        if anim_names.is_empty() {
            return Err(format!("no .webp files in {} for {pet}", src_dir.display()));
        }
        let mut anims = Vec::with_capacity(anim_names.len());
        for name in anim_names {
            let webp = src_dir.join(format!("{name}.webp"));
            let json = if use_optimized {
                let j = src_dir.join(format!("{name}.json"));
                if !j.is_file() {
                    return Err(format!("missing metadata {} for {pet}/{name}", j.display()));
                }
                Some(j)
            } else {
                None
            };
            anims.push((name, webp, json));
        }
        let assets_json = media_dir.join("ASSETS.json");
        plan.push(PetFiles {
            name: pet.clone(),
            mode: if use_optimized { "optimized" } else { "raw" },
            assets_json: assets_json.is_file().then_some(assets_json),
            anims,
        });
    }

    let mut base_file =
        File::open(base_exe).map_err(|e| format!("open base exe {}: {e}", base_exe.display()))?;
    let base_total_len = base_file
        .metadata()
        .map_err(|e| format!("stat base exe: {e}"))?
        .len();
    // If base_exe is already packed, strip its existing trailer cleanly.
    let base_exe_bytes = match read_footer(&base_file, base_total_len)? {
        Some(existing) => existing.payload_start,
        None => base_total_len,
    };
    base_file
        .seek(SeekFrom::Start(0))
        .map_err(|e| format!("seek base exe: {e}"))?;

    let out_parent = output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(out_parent)
        .map_err(|e| format!("create output dir {}: {e}", out_parent.display()))?;

    let tmp = tempfile::NamedTempFile::new_in(out_parent)
        .map_err(|e| format!("create temp file in {}: {e}", out_parent.display()))?;
    let mut writer =
        BufWriter::with_capacity(COPY_BUF_LEN, tmp.reopen().map_err(|e| e.to_string())?);
    let mut buf = vec![0u8; COPY_BUF_LEN];

    copy_exact_stream(&mut base_file, &mut writer, base_exe_bytes, &mut buf)?;
    let payload_start = base_exe_bytes;
    let mut cursor = payload_start;

    let mut index_pets = BTreeMap::new();
    let mut pet_summaries = Vec::with_capacity(plan.len());

    for pf in &plan {
        let mut pet_payload_bytes = 0u64;
        let assets_json_ref = match &pf.assets_json {
            Some(p) => {
                let s = append_file(p, &mut writer, &mut cursor, &mut buf)?;
                pet_payload_bytes += s.len;
                Some(s)
            }
            None => None,
        };
        let mut anims_map = BTreeMap::new();
        for (anim_name, webp_path, json_path_opt) in &pf.anims {
            let json_ref = match json_path_opt {
                Some(jp) => {
                    let s = append_file(jp, &mut writer, &mut cursor, &mut buf)?;
                    pet_payload_bytes += s.len;
                    Some(s)
                }
                None => None,
            };
            let webp_ref = append_file(webp_path, &mut writer, &mut cursor, &mut buf)?;
            pet_payload_bytes += webp_ref.len;
            anims_map.insert(
                anim_name.clone(),
                AnimEntry {
                    webp: webp_ref,
                    json: json_ref,
                },
            );
        }
        pet_summaries.push(PetPackSummary {
            pet: pf.name.clone(),
            mode: pf.mode.to_owned(),
            anim_count: anims_map.len(),
            payload_bytes: pet_payload_bytes,
            has_assets_json: assets_json_ref.is_some(),
        });
        index_pets.insert(
            pf.name.clone(),
            PetBundleEntry {
                assets_json: assets_json_ref,
                anims: anims_map,
            },
        );
    }

    let index = BundleIndex {
        version: BUNDLE_VERSION,
        pets: index_pets,
    };
    let index_bytes = serde_json::to_vec(&index).map_err(|e| format!("serialize index: {e}"))?;
    let index_offset = cursor;
    let index_len = index_bytes.len() as u64;
    writer
        .write_all(&index_bytes)
        .map_err(|e| format!("write bundle index: {e}"))?;
    cursor += index_len;

    let mut footer = [0u8; FOOTER_SIZE as usize];
    footer[0..8].copy_from_slice(&payload_start.to_le_bytes());
    footer[8..16].copy_from_slice(&index_offset.to_le_bytes());
    footer[16..24].copy_from_slice(&index_len.to_le_bytes());
    footer[24..32].copy_from_slice(FOOTER_MAGIC);
    writer
        .write_all(&footer)
        .map_err(|e| format!("write bundle footer: {e}"))?;
    cursor += FOOTER_SIZE;

    writer.flush().map_err(|e| format!("flush output: {e}"))?;
    drop(writer);

    let mut perms = std::fs::metadata(tmp.path())
        .map_err(|e| e.to_string())?
        .permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(tmp.path(), perms).map_err(|e| format!("chmod output: {e}"))?;

    tmp.persist(output)
        .map_err(|e| format!("persist {}: {e}", output.display()))?;

    Ok(PackSummary {
        output_path: output.to_path_buf(),
        base_exe_bytes,
        payload_bytes: index_offset - payload_start,
        index_bytes: index_len,
        total_bytes: cursor,
        pets: pet_summaries,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_pet_media(
        root: &Path,
        pet: &str,
        subdir: &str,
        anims: &[(&str, &[u8], Option<&[u8]>)],
        assets_json: Option<&[u8]>,
    ) {
        let media = root.join(pet).join("media");
        let dir = media.join(subdir);
        std::fs::create_dir_all(&dir).unwrap();
        if let Some(aj) = assets_json {
            std::fs::write(media.join("ASSETS.json"), aj).unwrap();
        }
        for (name, webp, json) in anims {
            std::fs::write(dir.join(format!("{name}.webp")), webp).unwrap();
            if let Some(j) = json {
                std::fs::write(dir.join(format!("{name}.json")), j).unwrap();
            }
        }
    }

    #[test]
    fn pack_raw_and_repack_idempotently() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("base-bin");
        let out1 = tmp.path().join("desktop-pet-aio");
        let out2 = tmp.path().join("desktop-pet-aio-repacked");
        let base_bytes = b"\x7fELFfake-binary-bytes-12345";
        std::fs::write(&base, base_bytes).unwrap();

        assert!(AssetBundle::open(&base).unwrap().is_none());

        write_pet_media(
            tmp.path(),
            "alpha-pet",
            "anim",
            &[("待机", b"RAW_WEBP_1", None)],
            Some(br#"{"status":"cleaned"}"#),
        );
        write_pet_media(
            tmp.path(),
            "beta-pet",
            "anim",
            &[("开心", b"RAW_WEBP_2", None), ("跳舞", b"RAW_WEBP_3", None)],
            None,
        );

        let summary = pack_bundle(
            &base,
            &out1,
            tmp.path(),
            &["alpha-pet".into(), "beta-pet".into()],
            false,
        )
        .unwrap();
        assert_eq!(summary.base_exe_bytes, base_bytes.len() as u64);
        assert_eq!(summary.pets.len(), 2);
        assert_eq!(summary.pets[0].mode, "raw");

        let bundle = AssetBundle::open(&out1).unwrap().expect("bundle present");
        assert!(bundle.has_pet("alpha-pet"));
        assert!(bundle.has_pet("beta-pet"));
        assert!(bundle.index.pets["alpha-pet"].anims["待机"].json.is_none());

        let f = File::open(&out1).unwrap();
        let s = bundle.index.pets["alpha-pet"].anims["待机"].webp;
        let mut read_back = vec![0u8; s.len as usize];
        f.read_exact_at(&mut read_back, s.offset).unwrap();
        assert_eq!(read_back, b"RAW_WEBP_1");

        // Re-packing strips previous trailer cleanly.
        let summary2 = pack_bundle(&out1, &out2, tmp.path(), &["alpha-pet".into()], false).unwrap();
        assert_eq!(summary2.base_exe_bytes, base_bytes.len() as u64);
        let bundle2 = AssetBundle::open(&out2).unwrap().expect("repacked bundle");
        assert!(bundle2.has_pet("alpha-pet"));
        assert!(!bundle2.has_pet("beta-pet"));
    }

    #[test]
    fn pack_optimized_mode_includes_metadata_json() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("base-bin");
        let out = tmp.path().join("desktop-pet-aio");
        std::fs::write(&base, b"\x7fELFbase").unwrap();
        write_pet_media(
            tmp.path(),
            "opt-pet",
            "optimized",
            &[("待机", b"OPT_WEBP", Some(br#"{"v":2}"#))],
            None,
        );
        let summary = pack_bundle(&base, &out, tmp.path(), &["opt-pet".into()], true).unwrap();
        assert_eq!(summary.pets[0].mode, "optimized");
        let bundle = AssetBundle::open(&out).unwrap().unwrap();
        assert!(bundle.index.pets["opt-pet"].anims["待机"].json.is_some());
    }

    #[test]
    fn rejects_corrupt_footer_offsets() {
        let tmp = tempfile::tempdir().unwrap();
        let bad = tmp.path().join("bad-bin");
        let mut bytes = vec![0u8; 64];
        bytes[32..40].copy_from_slice(&10u64.to_le_bytes());
        bytes[40..48].copy_from_slice(&9999u64.to_le_bytes());
        bytes[48..56].copy_from_slice(&5u64.to_le_bytes());
        bytes[56..64].copy_from_slice(FOOTER_MAGIC);
        std::fs::write(&bad, bytes).unwrap();
        assert!(AssetBundle::open(&bad).is_err());
    }
}
