#![no_main]
use libfuzzer_sys::fuzz_target;
use socker_core::{compose, image_ref::ImageRef, oci_manifest, oci_tar};

#[derive(Default, Debug, PartialEq, Eq)]
struct Sink {
    entries: Vec<(oci_tar::Entry, Vec<u8>)>,
    open: bool,
}
impl oci_tar::TarSink for Sink {
    fn begin(&mut self, entry: &oci_tar::Entry) -> Result<(), String> {
        assert!(!self.open);
        assert!(entry.path.is_empty() || oci_tar::normalize(&entry.path).as_deref() == Ok(entry.path.as_str()));
        self.entries.push((entry.clone(), Vec::new()));
        self.open = true;
        Ok(())
    }
    fn data(&mut self, bytes: &[u8]) -> Result<(), String> {
        assert!(self.open);
        self.entries.last_mut().unwrap().1.extend_from_slice(bytes);
        Ok(())
    }
    fn end(&mut self) -> Result<(), String> {
        assert!(self.open);
        self.open = false;
        Ok(())
    }
}
fn parse_tar(data: &[u8], chunk: usize) -> Option<Sink> {
    let mut parser = oci_tar::Parser::new();
    let mut sink = Sink::default();
    for piece in data.chunks(chunk) {
        parser.feed(piece, &mut sink).ok()?;
    }
    parser.finish().ok()?;
    assert!(!sink.open);
    Some(sink)
}
fuzz_target!(|data: &[u8]| {
    if data.len() > 64 * 1024 { return; }
    let platform = oci_manifest::Platform::parse("linux/amd64").unwrap();
    let _ = oci_manifest::select(data, &platform);
    let _ = oci_manifest::config_diff_ids(data, &platform, 1);
    // Streaming boundaries must not change accepted entries or payloads.
    let whole = parse_tar(data, data.len().max(1));
    let chunked = parse_tar(data, 257);
    assert_eq!(whole, chunked);
    if let Ok(text) = std::str::from_utf8(data) {
        if let Ok(reference) = ImageRef::parse(text) {
            assert_eq!(ImageRef::parse(&reference.canonical()).unwrap().canonical(), reference.canonical());
        }
        let _ = oci_tar::normalize(text);
        let _ = compose::parsear(text, "fuzz", None);
    }
});
