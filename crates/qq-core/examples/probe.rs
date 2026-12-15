use qq_core::key_provider::Passphrase;
use qq_core::nt_sqlcipher::EncryptedConnection;
use qq_core::wire::parse_fields;
use std::path::Path;
fn main() {
    let key_text = std::fs::read_to_string(".ntqq_key").unwrap();
    let pass = Passphrase::from_input(&key_text).unwrap();
    let enc = EncryptedConnection::open(Path::new("nt_msg.db"), pass.as_slice()).unwrap();
    let conn = enc.connection();
    let blob: Vec<u8> = conn
        .query_row(
            "SELECT [40800] FROM c2c_msg_table WHERE [40001]=7719189716111456134",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let top = parse_fields(&blob).unwrap();
    for f in &top {
        if f.number == 40800 {
            let sub = parse_fields(&f.bytes).unwrap();
            for sf in &sub {
                println!(
                    "field {} wire {} varint {} byteslen {}",
                    sf.number,
                    sf.wire_type,
                    sf.varint_value,
                    sf.bytes.len()
                );
                if sf.number == 47423 {
                    let inner = parse_fields(&sf.bytes).unwrap();
                    for x in &inner {
                        println!(
                            "    inner field {} wire {} varint {} byteslen {}",
                            x.number,
                            x.wire_type,
                            x.varint_value,
                            x.bytes.len()
                        );
                    }
                }
            }
        }
    }
    // also list voice sample fields
    let mut stmt = conn
        .prepare("SELECT [40001],[40800] FROM c2c_msg_table WHERE [40011]=6 LIMIT 2")
        .unwrap();
    let mut rows = stmt.query([]).unwrap();
    while let Some(r) = rows.next().unwrap() {
        let id: i64 = r.get(0).unwrap();
        let b: Vec<u8> = r.get(1).unwrap();
        println!("voice msg {id}");
        for f in parse_fields(&b).unwrap() {
            if f.number == 40800 {
                for sf in parse_fields(&f.bytes).unwrap() {
                    let preview = if sf.wire_type == 0 {
                        format!("{}", sf.varint_value)
                    } else {
                        String::from_utf8_lossy(&sf.bytes[..sf.bytes.len().min(24)]).to_string()
                    };
                    println!(
                        "  field {} wire {} varint {} len {} val {}",
                        sf.number,
                        sf.wire_type,
                        sf.varint_value,
                        sf.bytes.len(),
                        preview.replace('\n', " ")
                    );
                }
            }
        }
    }
}
