use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=src/duration.c");
    println!("cargo:rerun-if-env-changed=FFMPEG_DIR");
    let prefix = std::env::var_os("FFMPEG_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/native/ffmpeg")
        });
    let mut build = cc::Build::new();
    build.file("src/duration.c");
    if prefix.join("lib/libavformat.a").is_file() {
        build.include(prefix.join("include")).compile("duration");
        println!("cargo:rustc-link-search=native={}/lib", prefix.display());
        for lib in ["avformat", "avcodec", "avutil"] {
            println!("cargo:rustc-link-lib=static={lib}");
        }
        println!("cargo:rustc-link-lib=m");
    } else {
        let libs = ["libavformat", "libavcodec", "libavutil"];
        for lib in libs {
            let info = pkg_config::Config::new()
                .cargo_metadata(false)
                .probe(lib)
                .expect("Install FFmpeg development libraries or run scripts/build-ffmpeg.sh");
            build.includes(info.include_paths);
        }
        build.compile("duration");
        for lib in libs {
            pkg_config::probe_library(lib).unwrap();
        }
    }
}
