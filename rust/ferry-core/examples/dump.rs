//! Lists every entry of a .ferry file and verifies its content: `cargo run --example dump -- file.ferry [password]`.
use std::path::Path;

use ferry_core::packaging::PackageReader;

fn main() -> ferry_core::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let mut reader = PackageReader::open_file(Path::new(&args[1]), args.get(2).map(String::as_str))?;
    println!("header: {}", ferry_core::json::to_text(reader.header()));
    let (inventory, capture) = reader.read_manifest()?;
    println!(
        "inventory: {} items from {} ({} users)",
        inventory.items.len(),
        inventory.machine.computer_name,
        inventory.users.len()
    );
    println!("capture info: {}", capture.map(|c| c.included_item_ids.len().to_string()).unwrap_or("none".into()));
    let mut count = 0;
    while let Some(entry) = reader.next_entry()? {
        let bytes = reader.read_all_bytes(entry.header.length)?;
        if count < 8 {
            println!("{:?} {} ({} bytes, item {})", entry.kind(), entry.name(), bytes.len(), entry.item_id());
        }
        count += 1;
    }
    println!("{count} entries after the manifest, footer: {}", ferry_core::json::to_text(&reader.footer()));
    // Round-trip the inventory through the Rust model to compare with what .NET wrote.
    std::fs::write(std::env::temp_dir().join("ferry-inventory-rs.json"), ferry_core::json::to_text(&inventory)).ok();
    Ok(())
}
