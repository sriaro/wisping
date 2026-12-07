pub fn build(root: &std::path::Path) {
    use std::{env, fs, path::PathBuf};
    use resvg::{tiny_skia::{Pixmap, Transform}, usvg::{Options, Tree}};

    let icons = root.join("ui/icons");
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    println!("cargo:rerun-if-changed={}", icons.display());
    for file in fs::read_dir(icons).unwrap() {
        let path = file.unwrap().path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("svg") { continue; }
        let svg = fs::read(&path).unwrap();
        let tree = Tree::from_data(&svg, &Options::default()).unwrap();
        let mut pixmap = Pixmap::new(48, 48).unwrap();
        let transform = Transform::from_scale(48.0 / tree.size().width(), 48.0 / tree.size().height());
        resvg::render(&tree, transform, &mut pixmap.as_mut());
        let alpha: Vec<u8> = pixmap.data().as_chunks::<4>().0.iter().map(|pixel| pixel[3]).collect();
        fs::write(out.join(path.with_extension("mask").file_name().unwrap()), alpha).unwrap();
    }
    for name in ["shadow-0", "shadow-1", "shadow-2", "shadow-3", "shadow-4", "shadow-5", "shadow-6"] {
        let path = root.join("ui/art").join(format!("{name}.png"));
        println!("cargo:rerun-if-changed={}", path.display());
        let pixmap = Pixmap::decode_png(&fs::read(path).unwrap()).unwrap();
        let alpha: Vec<u8> = pixmap.data().as_chunks::<4>().0.iter().map(|pixel| pixel[3]).collect();
        fs::write(out.join(format!("{name}.mask")), alpha).unwrap();
    }
}
