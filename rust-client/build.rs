use aes_gcm::{
    aead::{Aead, KeyInit, Payload},
    Aes256Gcm, Nonce,
};
use flate2::{write::ZlibEncoder, Compression};
use rand::RngCore;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::env;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

const VAULT_AAD: &[u8] = b"h2o-civ6-ai-vault-v1";

fn compact_asset(rel: &str, raw: &[u8]) -> Vec<u8> {
    let low = rel.to_ascii_lowercase();
    if low.ends_with(".json") {
        let val: serde_json::Value =
            serde_json::from_slice(raw).unwrap_or_else(|e| panic!("Invalid JSON {rel}: {e}"));
        return serde_json::to_vec(&val).expect("serialize json");
    }
    if low.ends_with(".lua") {
        let txt = std::str::from_utf8(raw).expect("utf-8 lua");
        let mut out = String::with_capacity(txt.len());
        for ln in txt.lines() {
            let trimmed = ln.trim_start();
            if trimmed.is_empty() {
                continue;
            }
            if trimmed.starts_with("--") && !trimmed.starts_with("--[") {
                continue;
            }
            out.push_str(ln.trim_end());
            out.push('\n');
        }
        return out.into_bytes();
    }
    if low.ends_with(".js") {
        let txt = std::str::from_utf8(raw).expect("utf-8 js");
        let mut out = String::with_capacity(txt.len());
        for ln in txt.lines() {
            let trimmed = ln.trim_start();
            if trimmed.is_empty() || trimmed.starts_with("//") {
                continue;
            }
            out.push_str(ln.trim_end());
            out.push('\n');
        }
        return out.into_bytes();
    }
    raw.to_vec()
}

fn collect_assets(pkg_dir: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut assets = BTreeMap::new();
    let html = pkg_dir.join("spectator_ui.html");
    println!("cargo:rerun-if-changed={}", html.display());
    assets.insert(
        "spectator_ui.html".to_string(),
        fs::read(&html).unwrap_or_else(|e| panic!("Missing {}: {e}", html.display())),
    );

    let dirs: &[(&str, &str)] = &[
        ("hooks", ".js"),
        ("hooks/profiles", ".json"),
        ("lua_ops", ".lua"),
    ];
    for (sub, ext) in dirs {
        let dir = pkg_dir.join(sub);
        println!("cargo:rerun-if-changed={}", dir.display());
        let mut entries: Vec<PathBuf> = fs::read_dir(&dir)
            .unwrap_or_else(|e| panic!("Missing dir {}: {e}", dir.display()))
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| {
                p.is_file()
                    && p.file_name()
                        .and_then(|n| n.to_str())
                        .map(|s| s.to_ascii_lowercase().ends_with(ext))
                        .unwrap_or(false)
            })
            .collect();
        entries.sort();
        for p in entries {
            println!("cargo:rerun-if-changed={}", p.display());
            let rel = p
                .strip_prefix(pkg_dir)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            assets.insert(rel, fs::read(&p).expect("read asset"));
        }
    }
    assert!(
        assets.len() >= 15,
        "Expected at least 15 protected assets, found {}",
        assets.len()
    );
    assets
}

fn write_vault(out_dir: &Path, assets: &BTreeMap<String, Vec<u8>>) {
    let mut framed = Vec::new();
    framed.extend_from_slice(&(assets.len() as u32).to_be_bytes());
    for (name, raw) in assets {
        let nb = name.as_bytes();
        let data = compact_asset(name, raw);
        framed.extend_from_slice(&(nb.len() as u16).to_be_bytes());
        framed.extend_from_slice(nb);
        framed.extend_from_slice(&(data.len() as u32).to_be_bytes());
        framed.extend_from_slice(&data);
    }
    let mut enc = ZlibEncoder::new(Vec::new(), Compression::best());
    enc.write_all(&framed).unwrap();
    let compressed = enc.finish().unwrap();

    let mut key = [0u8; 32];
    let mut mask = [0u8; 32];
    let mut nonce_bytes = [0u8; 12];
    let mut rng = rand::thread_rng();
    rng.fill_bytes(&mut key);
    rng.fill_bytes(&mut mask);
    rng.fill_bytes(&mut nonce_bytes);

    let mut masked = [0u8; 32];
    for i in 0..32 {
        masked[i] = key[i] ^ mask[i];
    }

    let cipher = Aes256Gcm::new_from_slice(&key).unwrap();
    let ct = cipher
        .encrypt(
            Nonce::from_slice(&nonce_bytes),
            Payload {
                msg: &compressed,
                aad: VAULT_AAD,
            },
        )
        .expect("encrypt vault");

    let mut rs = String::new();
    rs.push_str(&format!("pub const VAULT_A: [u8; 16] = {:?};\n", &masked[..16]));
    rs.push_str(&format!("pub const VAULT_B: [u8; 16] = {:?};\n", &masked[16..]));
    rs.push_str(&format!("pub const VAULT_C: [u8; 16] = {:?};\n", &mask[..16]));
    rs.push_str(&format!("pub const VAULT_D: [u8; 16] = {:?};\n", &mask[16..]));
    rs.push_str(&format!("pub const VAULT_N: [u8; 12] = {:?};\n", &nonce_bytes));
    rs.push_str(&format!("pub const VAULT_P: &[u8] = &{:?};\n", ct));
    fs::write(out_dir.join("vault_data.rs"), rs).unwrap();
}

// --- Pure-Rust crisp Civ6 hex emblem RGBA + PNG + Windows .res generator ---

fn render_icon_rgba(size: u32) -> Vec<u8> {
    let mut rgba = vec![0u8; (size * size * 4) as usize];
    let s = size as f32;
    let cx = s * 0.5;
    let cy = s * 0.5;
    let hex_dist = |px: f32, py: f32| -> f32 {
        let ax = (px - cx).abs();
        let ay = (py - cy).abs();
        // Pointy-top regular hexagon SDF normalized to inradius
        (ax * 0.866_025_4 + ay * 0.5).max(ay)
    };
    let outer_r = s * 0.44;
    let ring_outer = s * 0.34;
    let ring_inner = s * 0.25;
    let core_r = s * 0.125;

    for y in 0..size {
        for x in 0..size {
            // 2x2 supersampling for crisp anti-aliased edges
            let mut acc = [0.0f32; 4];
            for sy in 0..2 {
                for sx in 0..2 {
                    let px = x as f32 + 0.25 + 0.5 * sx as f32;
                    let py = y as f32 + 0.25 + 0.5 * sy as f32;
                    let hd = hex_dist(px, py);
                    let cd = ((px - cx).powi(2) + (py - cy).powi(2)).sqrt();
                    let t = ((px + py) / (2.0 * s)).clamp(0.0, 1.0);
                    let (r, g, b, a) = if hd <= outer_r {
                        // Deep slate-blue badge gradient
                        let bg_r = 24.0 + 14.0 * t;
                        let bg_g = 52.0 + 46.0 * t;
                        let bg_b = 112.0 + 96.0 * t;
                        if cd <= core_r {
                            // Warm gold AI core node
                            (250.0, 204.0, 84.0, 255.0)
                        } else if hd <= ring_outer && hd >= ring_inner {
                            // Crisp white-cyan inner hex ring
                            (236.0, 246.0, 255.0, 255.0)
                        } else {
                            (bg_r, bg_g, bg_b, 255.0)
                        }
                    } else {
                        (0.0, 0.0, 0.0, 0.0)
                    };
                    acc[0] += r * (a / 255.0);
                    acc[1] += g * (a / 255.0);
                    acc[2] += b * (a / 255.0);
                    acc[3] += a;
                }
            }
            let a = (acc[3] * 0.25).round().clamp(0.0, 255.0) as u8;
            let idx = ((y * size + x) * 4) as usize;
            if a > 0 {
                let af = acc[3] / 255.0;
                rgba[idx] = (acc[0] / af).round().clamp(0.0, 255.0) as u8;
                rgba[idx + 1] = (acc[1] / af).round().clamp(0.0, 255.0) as u8;
                rgba[idx + 2] = (acc[2] / af).round().clamp(0.0, 255.0) as u8;
                rgba[idx + 3] = a;
            }
        }
    }
    rgba
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

fn png_chunk(kind: &[u8; 4], data: &[u8], out: &mut Vec<u8>) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let mut crc_in = Vec::with_capacity(4 + data.len());
    crc_in.extend_from_slice(kind);
    crc_in.extend_from_slice(data);
    out.extend_from_slice(&crc32(&crc_in).to_be_bytes());
}

fn encode_png(size: u32, rgba: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&[137, 80, 78, 71, 13, 10, 26, 10]);
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&size.to_be_bytes());
    ihdr.extend_from_slice(&size.to_be_bytes());
    ihdr.push(8); // bit depth
    ihdr.push(6); // RGBA
    ihdr.push(0);
    ihdr.push(0);
    ihdr.push(0);
    png_chunk(b"IHDR", &ihdr, &mut out);

    let mut raw = Vec::with_capacity(((size * 4 + 1) * size) as usize);
    for y in 0..size {
        raw.push(0); // filter none
        let row = &rgba[(y * size * 4) as usize..((y + 1) * size * 4) as usize];
        raw.extend_from_slice(row);
    }
    let mut z = ZlibEncoder::new(Vec::new(), Compression::best());
    z.write_all(&raw).unwrap();
    let idat = z.finish().unwrap();
    png_chunk(b"IDAT", &idat, &mut out);
    png_chunk(b"IEND", &[], &mut out);
    out
}

fn res_push_record(res: &mut Vec<u8>, res_type: u16, res_id: u16, data: &[u8]) {
    // RES header: DataSize(4), HeaderSize(4), TYPE(0xFFFF, type_id), NAME(0xFFFF, name_id),
    // DataVersion(4), MemoryFlags(2), LanguageId(2), Version(4), Characteristics(4)
    // HeaderSize = 32 bytes (already 4-byte aligned)
    res.extend_from_slice(&(data.len() as u32).to_le_bytes());
    res.extend_from_slice(&32u32.to_le_bytes());
    res.extend_from_slice(&0xFFFFu16.to_le_bytes());
    res.extend_from_slice(&res_type.to_le_bytes());
    res.extend_from_slice(&0xFFFFu16.to_le_bytes());
    res.extend_from_slice(&res_id.to_le_bytes());
    res.extend_from_slice(&0u32.to_le_bytes()); // DataVersion
    res.extend_from_slice(&0x0030u16.to_le_bytes()); // MOVEABLE | PURE
    res.extend_from_slice(&0x0409u16.to_le_bytes()); // en-US
    res.extend_from_slice(&0u32.to_le_bytes()); // Version
    res.extend_from_slice(&0u32.to_le_bytes()); // Characteristics
    res.extend_from_slice(data);
    while res.len() % 4 != 0 {
        res.push(0);
    }
}

fn write_icon_and_res(out_dir: &Path) -> PathBuf {
    let rgba32 = render_icon_rgba(32);
    let rgba64 = render_icon_rgba(64);
    let png32 = encode_png(32, &rgba32);
    let png64 = encode_png(64, &rgba64);

    let icon_rs = format!(
        "pub const APP_ICON_32_RGBA: &[u8] = &{:?};\npub const APP_ICON_32_SIZE: u32 = 32;\n",
        rgba32
    );
    fs::write(out_dir.join("app_icon_rgba.rs"), icon_rs).unwrap();

    // Build Win32 .res file with RT_ICON (3), RT_GROUP_ICON (14), RT_MANIFEST (24)
    let mut res = Vec::new();
    // 32-byte null resource header required at start of 32-bit .res file
    res_push_record(&mut res, 0, 0, &[]);

    // RT_ICON = 3
    res_push_record(&mut res, 3, 1, &png32);
    res_push_record(&mut res, 3, 2, &png64);

    // RT_GROUP_ICON = 14 (NEWHEADER + 2 GRPICONDIRENTRY)
    let mut grp = Vec::new();
    grp.extend_from_slice(&0u16.to_le_bytes()); // reserved
    grp.extend_from_slice(&1u16.to_le_bytes()); // type = icon
    grp.extend_from_slice(&2u16.to_le_bytes()); // count = 2
    for &(dim, len, id) in &[(32u8, png32.len() as u32, 1u16), (64u8, png64.len() as u32, 2u16)] {
        grp.push(dim); // width
        grp.push(dim); // height
        grp.push(0); // color count
        grp.push(0); // reserved
        grp.extend_from_slice(&1u16.to_le_bytes()); // planes
        grp.extend_from_slice(&32u16.to_le_bytes()); // bpp
        grp.extend_from_slice(&len.to_le_bytes()); // bytes in res
        grp.extend_from_slice(&id.to_le_bytes()); // icon ID
    }
    res_push_record(&mut res, 14, 1, &grp);

    // RT_MANIFEST = 24 (ID 1): PerMonitorV2 DPI awareness + Win10/11 compatibility
    let manifest = br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <assemblyIdentity version="0.0.5.0" processorArchitecture="amd64" name="h2o.civ6.ai.client" type="win32"/>
  <description>h2o Civ 6 Cloud AI Companion</description>
  <compatibility xmlns="urn:schemas-microsoft-com:compatibility.v1">
    <application>
      <supportedOS Id="{8e0f7a12-bfb3-4fe8-b9a5-48fd50a15a9a}"/>
    </application>
  </compatibility>
  <application xmlns="urn:schemas-microsoft-com:asm.v3">
    <windowsSettings>
      <dpiAware xmlns="http://schemas.microsoft.com/SMI/2005/WindowsSettings">true/pm</dpiAware>
      <dpiAwareness xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">PerMonitorV2</dpiAwareness>
    </windowsSettings>
  </application>
  <trustInfo xmlns="urn:schemas-microsoft-com:asm.v3">
    <security>
      <requestedPrivileges>
        <requestedExecutionLevel level="asInvoker" uiAccess="false"/>
      </requestedPrivileges>
    </security>
  </trustInfo>
</assembly>
"#;
    res_push_record(&mut res, 24, 1, manifest);

    let res_path = out_dir.join("app.res");
    fs::write(&res_path, &res).unwrap();
    res_path
}

// --- Slim x86_64-only Frida embedded blob extractor (strips ~39 MB unused x86/iOS + zlib-compresses x64) ---

fn find_frida_core_lib() -> Option<PathBuf> {
    if let Ok(dir) = env::var("FRIDA_DEVKIT_DIR") {
        let p = PathBuf::from(dir).join("frida-core.lib");
        if p.is_file() {
            return Some(p);
        }
    }
    if let Ok(flags) = env::var("CARGO_ENCODED_RUSTFLAGS") {
        let parts: Vec<&str> = flags.split('\x1f').collect();
        for (i, part) in parts.iter().enumerate() {
            let candidate_dir = if let Some(rest) = part.strip_prefix("native=") {
                Some(rest)
            } else if let Some(rest) = part.strip_prefix("-Lnative=") {
                Some(rest)
            } else if *part == "-L" {
                parts
                    .get(i + 1)
                    .and_then(|next| next.strip_prefix("native=").or(Some(*next)))
            } else {
                None
            };
            if let Some(d) = candidate_dir {
                let p = PathBuf::from(d).join("frida-core.lib");
                if p.is_file() {
                    return Some(p);
                }
            }
        }
    }
    None
}

fn read_ar_members(lib_path: &Path, suffixes: &[&str]) -> HashMap<String, Vec<u8>> {
    let mut f = File::open(lib_path).expect("open frida-core.lib");
    let mut magic = [0u8; 8];
    f.read_exact(&mut magic).expect("read ar magic");
    assert_eq!(&magic, b"!<arch>\n", "Invalid COFF archive magic");

    let mut longnames = Vec::new();
    let mut out = HashMap::new();
    let mut hdr = [0u8; 60];

    while out.len() < suffixes.len() {
        let pos = f.stream_position().unwrap();
        if pos % 2 == 1 {
            let mut pad = [0u8; 1];
            if f.read(&mut pad).unwrap_or(0) == 0 {
                break;
            }
        }
        if f.read_exact(&mut hdr).is_err() {
            break;
        }
        let raw_name = std::str::from_utf8(&hdr[..16]).unwrap_or("").trim();
        let size: u64 = std::str::from_utf8(&hdr[48..58])
            .unwrap_or("0")
            .trim()
            .parse()
            .unwrap_or(0);
        if raw_name == "//" {
            longnames = vec![0u8; size as usize];
            f.read_exact(&mut longnames).unwrap();
            continue;
        }
        let resolved_name = if let Some(off_str) = raw_name.strip_prefix('/') {
            if let Ok(off) = off_str.parse::<usize>() {
                let end = longnames[off..]
                    .iter()
                    .position(|&b| b == 0 || b == b'\n')
                    .map(|p| off + p)
                    .unwrap_or(longnames.len());
                String::from_utf8_lossy(&longnames[off..end]).into_owned()
            } else {
                raw_name.to_string()
            }
        } else {
            raw_name.trim_end_matches('/').to_string()
        };

        if let Some(&matched) = suffixes.iter().find(|&&suf| resolved_name.ends_with(suf)) {
            let mut buf = vec![0u8; size as usize];
            f.read_exact(&mut buf).unwrap();
            out.insert(matched.to_string(), buf);
        } else {
            f.seek(SeekFrom::Current(size as i64)).unwrap();
        }
    }
    out
}

fn extract_coff_section_blobs<'a>(obj: &'a [u8], wanted: &[&str]) -> HashMap<String, &'a [u8]> {
    let nsec = u16::from_le_bytes([obj[2], obj[3]]) as usize;
    let sym_off = u32::from_le_bytes([obj[8], obj[9], obj[10], obj[11]]) as usize;
    let nsym = u32::from_le_bytes([obj[12], obj[13], obj[14], obj[15]]) as usize;
    let opt_sz = u16::from_le_bytes([obj[16], obj[17]]) as usize;

    let mut sec_slices: Vec<(usize, usize)> = Vec::with_capacity(nsec);
    let sec_base = 20 + opt_sz;
    for s in 0..nsec {
        let sh = &obj[sec_base + s * 40..sec_base + (s + 1) * 40];
        let raw_sz = u32::from_le_bytes([sh[16], sh[17], sh[18], sh[19]]) as usize;
        let raw_ptr = u32::from_le_bytes([sh[20], sh[21], sh[22], sh[23]]) as usize;
        sec_slices.push((raw_ptr, raw_sz));
    }

    let str_off = sym_off + nsym * 18;
    let mut by_sec: HashMap<usize, Vec<(usize, String)>> = HashMap::new();
    let mut i = 0usize;
    while i < nsym {
        let so = sym_off + i * 18;
        let val = u32::from_le_bytes([obj[so + 8], obj[so + 9], obj[so + 10], obj[so + 11]]) as usize;
        let secnum = i16::from_le_bytes([obj[so + 12], obj[so + 13]]);
        let sclass = obj[so + 16];
        let naux = obj[so + 17] as usize;
        if sclass == 2 && secnum > 0 {
            let name = if obj[so..so + 4] == [0, 0, 0, 0] {
                let st = u32::from_le_bytes([obj[so + 4], obj[so + 5], obj[so + 6], obj[so + 7]]) as usize;
                let end = obj[str_off + st..]
                    .iter()
                    .position(|&b| b == 0)
                    .map(|p| str_off + st + p)
                    .unwrap_or(obj.len());
                String::from_utf8_lossy(&obj[str_off + st..end]).into_owned()
            } else {
                let end = obj[so..so + 8].iter().position(|&b| b == 0).unwrap_or(8);
                String::from_utf8_lossy(&obj[so..so + end]).into_owned()
            };
            by_sec.entry(secnum as usize).or_default().push((val, name));
        }
        i += 1 + naux;
    }

    let mut result = HashMap::new();
    for (sec_idx, mut syms) in by_sec {
        syms.sort_by_key(|(v, _)| *v);
        let (raw_ptr, raw_sz) = sec_slices[sec_idx - 1];
        for (idx, (start, name)) in syms.iter().enumerate() {
            if wanted.contains(&name.as_str()) {
                let end = syms.get(idx + 1).map(|(v, _)| *v).unwrap_or(raw_sz);
                result.insert(name.clone(), &obj[raw_ptr + *start..raw_ptr + end]);
            }
        }
    }
    result
}

fn try_generate_slim_frida_blobs(out_dir: &Path) -> bool {
    println!("cargo:rustc-check-cfg=cfg(frida_slim_blobs)");
    println!("cargo:rerun-if-env-changed=CIV6_FULL_FRIDA_BLOBS");
    if env::var("CIV6_FULL_FRIDA_BLOBS").as_deref() == Ok("1") {
        return false;
    }
    let Some(lib_path) = find_frida_core_lib() else {
        return false;
    };

    let blob_dir = out_dir.join("frida_x64");
    fs::create_dir_all(&blob_dir).unwrap();
    let rs_path = out_dir.join("frida_slim_blobs.rs");

    let lib_meta = fs::metadata(&lib_path).unwrap();
    let stamp_val = format!("{}:{}", lib_path.display(), lib_meta.len());
    let stamp_path = blob_dir.join("stamp.txt");
    let specs: &[(&str, &str, &str, &str)] = &[
        (
            "frida_data_agent_get_frida_agent_x86_64_dll_blob",
            "_frida_data_agent_frida_agent_x86_64_dll",
            "frida-agent-x86_64.dll",
            "agent",
        ),
        (
            "frida_data_agent_get_dbghelp_x86_64_dll_blob",
            "_frida_data_agent_dbghelp_x86_64_dll",
            "dbghelp-x86_64.dll",
            "agent",
        ),
        (
            "frida_data_agent_get_symsrv_x86_64_dll_blob",
            "_frida_data_agent_symsrv_x86_64_dll",
            "symsrv-x86_64.dll",
            "agent",
        ),
        (
            "frida_data_helper_get_frida_helper_x86_64_exe_blob",
            "_frida_data_helper_frida_helper_x86_64_exe",
            "frida-helper-x86_64.exe",
            "helper",
        ),
    ];

    let cache_valid = fs::read_to_string(&stamp_path).ok().as_deref() == Some(stamp_val.as_str())
        && rs_path.is_file()
        && specs
            .iter()
            .all(|(_, _, fname, _)| blob_dir.join(format!("{fname}.zlib")).is_file());

    if !cache_valid {
        let members = read_ar_members(
            &lib_path,
            &[
                "frida-data-agent-blob.obj",
                "frida-data-helper-process-blob.obj",
                "frida-data-agent.c.obj",
                "frida-data-helper-process.c.obj",
            ],
        );
        let agent_blob = members
            .get("frida-data-agent-blob.obj")
            .expect("missing frida-data-agent-blob.obj");
        let helper_blob = members
            .get("frida-data-helper-process-blob.obj")
            .expect("missing frida-data-helper-process-blob.obj");
        let agent_c = members
            .get("frida-data-agent.c.obj")
            .expect("missing frida-data-agent.c.obj");
        let helper_c = members
            .get("frida-data-helper-process.c.obj")
            .expect("missing frida-data-helper-process.c.obj");

        let agent_slices = extract_coff_section_blobs(
            agent_blob,
            &[
                "_frida_data_agent_frida_agent_x86_64_dll",
                "_frida_data_agent_dbghelp_x86_64_dll",
                "_frida_data_agent_symsrv_x86_64_dll",
            ],
        );
        let helper_slices = extract_coff_section_blobs(
            helper_blob,
            &["_frida_data_helper_frida_helper_x86_64_exe"],
        );

        let mut code = String::from(
            "use flate2::read::ZlibDecoder;\n\
             use std::io::Read;\n\
             use std::sync::OnceLock;\n\n\
             #[repr(C)]\n\
             pub struct FridaDataBlob {\n\
                 pub name: *const u8,\n\
                 pub data: *const u8,\n\
                 pub size: u32,\n\
                 pub uncompressed_size: u32,\n\
                 pub sha256: *const u8,\n\
             }\n\n\
             static EMPTY_BYTES: [u8; 1] = [0];\n\
             const EMPTY_SHA256: &[u8] = b\"e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855\\0\";\n\n\
             fn inflate_blob(slot: &'static OnceLock<Vec<u8>>, zbytes: &[u8], expected_len: usize) -> &'static [u8] {\n\
                 slot.get_or_init(|| {\n\
                     let mut dec = ZlibDecoder::new(zbytes);\n\
                     let mut buf = Vec::with_capacity(expected_len);\n\
                     dec.read_to_end(&mut buf).expect(\"inflate frida x64 blob\");\n\
                     assert_eq!(buf.len(), expected_len, \"frida x64 blob size mismatch\");\n\
                     buf\n\
                 }).as_slice()\n\
             }\n\n",
        );

        let mut keep_fns: Vec<String> = Vec::new();
        for &(fn_name, sym_name, file_name, group) in specs {
            let (raw, verifier) = if group == "agent" {
                (*agent_slices.get(sym_name).expect("missing agent x64 slice"), agent_c.as_slice())
            } else {
                (*helper_slices.get(sym_name).expect("missing helper x64 slice"), helper_c.as_slice())
            };
            let digest = hex::encode(Sha256::digest(raw));
            assert!(
                verifier.windows(digest.len()).any(|w| w == digest.as_bytes()),
                "SHA-256 mismatch for {file_name}: computed {digest} not found in frida-core.lib"
            );

            let mut enc = ZlibEncoder::new(Vec::new(), Compression::best());
            enc.write_all(raw).unwrap();
            let comp = enc.finish().unwrap();
            let zpath = blob_dir.join(format!("{file_name}.zlib"));
            fs::write(&zpath, &comp).unwrap();

            let upper = file_name
                .to_ascii_uppercase()
                .replace(['-', '.'], "_");
            code.push_str(&format!(
                "static SLOT_{upper}: OnceLock<Vec<u8>> = OnceLock::new();\n\
                 static ZDATA_{upper}: &[u8] = include_bytes!(concat!(env!(\"OUT_DIR\"), \"/frida_x64/{file_name}.zlib\"));\n\
                 #[no_mangle]\n\
                 pub unsafe extern \"C\" fn {fn_name}(out: *mut FridaDataBlob) {{\n\
                     let bytes = inflate_blob(&SLOT_{upper}, ZDATA_{upper}, {raw_len});\n\
                     *out = FridaDataBlob {{\n\
                         name: b\"{file_name}\\0\".as_ptr(),\n\
                         data: bytes.as_ptr(),\n\
                         size: {raw_len}u32,\n\
                         uncompressed_size: {raw_len}u32,\n\
                         sha256: b\"{digest}\\0\".as_ptr(),\n\
                     }};\n\
                 }}\n\n",
                raw_len = raw.len(),
            ));
            keep_fns.push(fn_name.to_string());
        }

        let empty_specs: &[(&str, &str)] = &[
            ("frida_data_agent_get_frida_agent_x86_dll_blob", "frida-agent-x86.dll"),
            ("frida_data_agent_get_frida_agent_arm64_dll_blob", "frida-agent-arm64.dll"),
            ("frida_data_agent_get_dbghelp_x86_dll_blob", "dbghelp-x86.dll"),
            ("frida_data_agent_get_dbghelp_arm64_dll_blob", "dbghelp-arm64.dll"),
            ("frida_data_agent_get_symsrv_x86_dll_blob", "symsrv-x86.dll"),
            ("frida_data_agent_get_symsrv_arm64_dll_blob", "symsrv-arm64.dll"),
            ("frida_data_helper_get_frida_helper_x86_exe_blob", "frida-helper-x86.exe"),
            ("frida_data_helper_get_frida_helper_arm64_exe_blob", "frida-helper-arm64.exe"),
            ("frida_data_idund_get_idund_exe_blob", "idund.exe"),
        ];
        for &(fn_name, file_name) in empty_specs {
            code.push_str(&format!(
                "#[no_mangle]\n\
                 pub unsafe extern \"C\" fn {fn_name}(out: *mut FridaDataBlob) {{\n\
                     *out = FridaDataBlob {{\n\
                         name: b\"{file_name}\\0\".as_ptr(),\n\
                         data: EMPTY_BYTES.as_ptr(),\n\
                         size: 0,\n\
                         uncompressed_size: 0,\n\
                         sha256: EMPTY_SHA256.as_ptr(),\n\
                     }};\n\
                 }}\n\n"
            ));
            keep_fns.push(fn_name.to_string());
        }

        code.push_str(&format!(
            "#[used]\n\
             static _KEEP_FRIDA_SLIM_GETTERS: [unsafe extern \"C\" fn(*mut FridaDataBlob); {}] = [\n    {}\n];\n",
            keep_fns.len(),
            keep_fns.join(",\n    ")
        ));

        fs::write(&rs_path, code).unwrap();
        fs::write(&stamp_path, &stamp_val).unwrap();
    }

    println!("cargo:rustc-cfg=frida_slim_blobs");
    true
}

fn main() {
    println!("cargo:rerun-if-env-changed=FRIDA_DEVKIT_DIR");
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    let pkg_dir = manifest_dir.parent().unwrap().join("civ6_ai_client");

    let assets = collect_assets(&pkg_dir);
    write_vault(&out_dir, &assets);
    let res_path = write_icon_and_res(&out_dir);
    let _slim_enabled = try_generate_slim_frida_blobs(&out_dir);

    if let Ok(frida_dir) = env::var("FRIDA_DEVKIT_DIR") {
        println!("cargo:rustc-link-search=native={frida_dir}");
    }
    println!("cargo:rustc-link-lib=static=frida-core");
    for lib in [
        "advapi32",
        "bcrypt",
        "comctl32",
        "crypt32",
        "dnsapi",
        "dwmapi",
        "gdi32",
        "imm32",
        "iphlpapi",
        "kernel32",
        "ntdll",
        "ole32",
        "oleaut32",
        "propsys",
        "psapi",
        "secur32",
        "setupapi",
        "shell32",
        "shlwapi",
        "user32",
        "userenv",
        "uxtheme",
        "version",
        "winmm",
        "ws2_32",
    ] {
        println!("cargo:rustc-link-lib={lib}");
    }
    // Embed Win32 icon + DPI-aware manifest into the final binary only (not tests unless desired)
    println!("cargo:rustc-link-arg-bin=civ6-ai-client={}", res_path.display());
}
