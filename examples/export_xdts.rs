use std::{
    env,
    fs::File,
    io::{BufWriter, Write},
};

use clipfile::ClipFile;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    const USAGE: &str = "usage: export_xdts <input.clip> <output.xdts> [--timeline-id <MainId>]";
    let mut args = env::args_os().skip(1);
    let input = args.next().ok_or(USAGE)?;
    let output = args.next().ok_or(USAGE)?;
    let timeline_id = match args.next() {
        None => None,
        Some(flag) if flag == "--timeline-id" => Some(
            args.next()
                .and_then(|arg| arg.into_string().ok())
                .ok_or(USAGE)?
                .parse()?,
        ),
        Some(_) => return Err(USAGE.into()),
    };
    if args.next().is_some() {
        return Err(USAGE.into());
    }

    let mut clip = ClipFile::open(File::open(input)?)?;
    let text = clip.generate_xdts(timeline_id)?;
    let mut writer = BufWriter::new(File::create_new(output)?);
    writer.write_all(text.as_bytes())?;
    writer.flush()?;
    Ok(())
}
