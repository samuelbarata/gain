//! Build script for `gain-ui`: generates a multi-size Windows `.ico` from
//! `assets/icons/app_icon.svg` and embeds the icon + version metadata into `gain.exe`.

fn main() {
    println!("cargo:rerun-if-changed=assets/icons/app_icon.svg");
    println!("cargo:rerun-if-env-changed=GAIN_ICO_OUT");
    println!("cargo:rerun-if-env-changed=GAIN_ICON_PNG_OUT");

    #[cfg(windows)]
    embed_windows_resources();

    #[cfg(target_os = "macos")]
    export_macos_icon_png();
}

#[cfg(target_os = "macos")]
fn export_macos_icon_png() {
    use std::fs;
    use std::path::PathBuf;

    let Ok(out_path) = std::env::var("GAIN_ICON_PNG_OUT") else {
        return;
    };
    if out_path.trim().is_empty() {
        return;
    }

    let svg_bytes =
        fs::read("assets/icons/app_icon.svg").expect("failed to read assets/icons/app_icon.svg");
    let opts = resvg::usvg::Options::default();
    let tree = resvg::usvg::Tree::from_data(&svg_bytes, &opts).expect("valid app_icon.svg");
    let svg_size = tree.size();

    let size = 1024u32;
    let mut pixmap = resvg::tiny_skia::Pixmap::new(size, size).expect("valid pixmap size");
    let sx = size as f32 / svg_size.width();
    let sy = size as f32 / svg_size.height();
    let transform = resvg::tiny_skia::Transform::from_scale(sx, sy);
    resvg::render(&tree, transform, &mut pixmap.as_mut());
    let png = pixmap.encode_png().expect("encode 1024px PNG icon");

    let target = PathBuf::from(&out_path);
    if let Some(parent) = target.parent() {
        let _ = fs::create_dir_all(parent);
    }
    fs::write(&target, &png).expect("failed to write macOS icon PNG");
}

#[cfg(windows)]
fn embed_windows_resources() {
    use std::fs;
    use std::path::PathBuf;

    let out_dir = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR not set"));
    let ico_path = out_dir.join("gain.ico");

    let svg_bytes =
        fs::read("assets/icons/app_icon.svg").expect("failed to read assets/icons/app_icon.svg");
    let ico_bytes = build_png_ico(&svg_bytes, &[16, 32, 48, 256]);
    fs::write(&ico_path, &ico_bytes).expect("failed to write gain.ico");

    // Also allow CI / release scripts to capture the generated `.ico` for Inno Setup.
    if let Ok(extra_path) = std::env::var("GAIN_ICO_OUT")
        && !extra_path.trim().is_empty()
    {
        if let Some(parent) = PathBuf::from(&extra_path).parent() {
            let _ = fs::create_dir_all(parent);
        }
        let _ = fs::write(&extra_path, &ico_bytes);
    }

    let mut res = winresource::WindowsResource::new();
    res.set_icon(ico_path.to_str().expect("valid UTF-8 ico path"));
    res.set("ProductName", "GainMixer");
    res.set("FileDescription", "GainMixer — Rule-Based Windows Volume Mixer");
    res.set("OriginalFilename", "gain.exe");
    res.set("InternalName", "gain");
    res.compile().expect("failed to compile Windows resources");
}

/// Builds a standard Windows `.ico` containing PNG-encoded frames for each size in `sizes`.
#[cfg(windows)]
fn build_png_ico(svg_bytes: &[u8], sizes: &[u32]) -> Vec<u8> {
    let opts = resvg::usvg::Options::default();
    let tree = resvg::usvg::Tree::from_data(svg_bytes, &opts).expect("valid app_icon.svg");
    let svg_size = tree.size();

    let mut png_frames: Vec<(u32, Vec<u8>)> = Vec::with_capacity(sizes.len());
    for &size in sizes {
        let mut pixmap = resvg::tiny_skia::Pixmap::new(size, size).expect("valid pixmap size");
        let sx = size as f32 / svg_size.width();
        let sy = size as f32 / svg_size.height();
        let transform = resvg::tiny_skia::Transform::from_scale(sx, sy);
        resvg::render(&tree, transform, &mut pixmap.as_mut());
        let png = pixmap.encode_png().expect("encode PNG frame");
        png_frames.push((size, png));
    }

    let count = png_frames.len() as u16;
    let header_len = 6 + (png_frames.len() * 16);
    let total_len: usize = header_len + png_frames.iter().map(|(_, p)| p.len()).sum::<usize>();
    let mut out = Vec::with_capacity(total_len);

    // ICONDIR header (6 bytes)
    out.extend_from_slice(&0u16.to_le_bytes()); // Reserved
    out.extend_from_slice(&1u16.to_le_bytes()); // Type = 1 (ICO)
    out.extend_from_slice(&count.to_le_bytes());

    // ICONDIRENTRY table (16 bytes each)
    let mut offset = header_len as u32;
    for (size, png) in &png_frames {
        let dim = if *size >= 256 { 0u8 } else { *size as u8 };
        out.push(dim); // Width
        out.push(dim); // Height
        out.push(0); // Color count
        out.push(0); // Reserved
        out.extend_from_slice(&1u16.to_le_bytes()); // Color planes
        out.extend_from_slice(&32u16.to_le_bytes()); // Bits per pixel
        out.extend_from_slice(&(png.len() as u32).to_le_bytes()); // Image size
        out.extend_from_slice(&offset.to_le_bytes()); // Image offset
        offset += png.len() as u32;
    }

    // PNG payloads
    for (_, png) in png_frames {
        out.extend_from_slice(&png);
    }

    out
}
