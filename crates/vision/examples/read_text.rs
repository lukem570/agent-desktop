//! Prints the text and controls in a PNG file: `read_text FILE...`

fn main() -> anyhow::Result<()> {
    for path in std::env::args().skip(1) {
        let image = image::DynamicImage::from(agent_desktop_vision::open_png(path.as_ref())?);
        let image = image.into_rgb8();
        let lines = agent_desktop_vision::read_text(&image, "eng")?;
        println!("file {path}");
        for word in lines.iter().flat_map(|line| &line.words) {
            let (x, y) = word.rect.center();
            println!("word\t{}\t{x}\t{y}", word.text);
        }
        for control in agent_desktop_vision::find_controls(&image, &lines) {
            println!("control\t{:?}\t{:?}\t{}", control.kind, control.rect, control.text);
        }
    }
    Ok(())
}
