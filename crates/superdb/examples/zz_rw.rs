fn main() {
    let p = std::env::args().nth(1).unwrap();
    let go = std::fs::read(&p).unwrap();
    let mut r = superdb::bsup::Reader::new(&go[..]);
    let mut vals = Vec::new();
    while let Some(v) = r.next_value().unwrap() {
        vals.push(v);
    }
    let mut w = superdb::bsup::Writer::with_options(
        Vec::new(),
        superdb::bsup::WriterOptions {
            column_frames: true,
            ..Default::default()
        },
    );
    for v in &vals {
        w.write_value(v).unwrap();
    }
    let ours = w.finish().unwrap();
    std::fs::write(
        "/private/tmp/claude-501/s/875071463135/scratchpad/ours.bsup",
        &ours,
    )
    .unwrap();
    let i = go
        .iter()
        .zip(&ours)
        .position(|(a, b)| a != b)
        .unwrap_or(go.len().min(ours.len()));
    println!("go {} ours {} first diff at {i}", go.len(), ours.len());
}
