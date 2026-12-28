//! Convert an .osm.pbf file to OSM XML (used to feed the C++ reference
//! implementation, which only reads XML).
//!
//! Usage: cargo run --release --example pbf2osm -- [--renumber] in.osm.pbf > out.osm
//!
//! `--renumber` replaces the ids of each type by 1, 2, 3, ... in file order
//! (references to elements outside the file get ids after those). The C++
//! id-to-index maps take space proportional to the largest id, so dense ids
//! make size comparisons on real extracts meaningful.

use overpass::model::format_timestamp;
use overpass::model::{ElemType, Id};
use overpass::output::escape_xml;
use overpass::update::{Elem, pbf};
use std::collections::HashMap;
use std::io::Write;

/// Old id -> new id for each element type.
#[derive(Default)]
struct Renumber {
    maps: [HashMap<Id, Id>; 3],
    next: [Id; 3],
}

impl Renumber {
    fn assign(&mut self, t: usize, id: Id) {
        let n = &mut self.next[t];
        self.maps[t].entry(id).or_insert_with(|| {
            *n += 1;
            *n
        });
    }
    fn get(&mut self, t: usize, id: Id) -> Id {
        self.assign(t, id);
        self.maps[t][&id]
    }
}

fn esc(s: &str) -> String {
    let mut v = Vec::new();
    escape_xml(s, &mut v);
    String::from_utf8(v).unwrap()
}

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let renumber = args.iter().any(|a| a == "--renumber");
    let path = args
        .iter()
        .find(|a| !a.starts_with("--"))
        .expect("usage: pbf2osm [--renumber] <file.osm.pbf>")
        .clone();
    let mut ren: Option<Renumber> = None;
    if renumber {
        // First pass: ids of the elements in the file, in file order.
        let mut r = Renumber::default();
        pbf::read(std::path::Path::new(&path), false, |c| {
            let t = match &c.elem {
                Elem::Node(_) => 0,
                Elem::Way(_) => 1,
                Elem::Relation(_) => 2,
            };
            r.assign(t, c.elem.id());
            Ok(())
        })?;
        ren = Some(r);
    }
    let out = std::io::stdout();
    let mut w = std::io::BufWriter::new(out.lock());
    writeln!(
        w,
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<osm version=\"0.6\">"
    )?;
    pbf::read(std::path::Path::new(&path), false, |mut c| {
        if let Some(r) = ren.as_mut() {
            match &mut c.elem {
                Elem::Node(n) => n.id = r.get(0, n.id),
                Elem::Way(x) => {
                    x.id = r.get(1, x.id);
                    for nd in x.nodes.iter_mut() {
                        *nd = r.get(0, *nd);
                    }
                }
                Elem::Relation(x) => {
                    x.id = r.get(2, x.id);
                    for m in x.members.iter_mut() {
                        let t = match m.mtype {
                            ElemType::Node => 0,
                            ElemType::Way => 1,
                            _ => 2,
                        };
                        m.id = r.get(t, m.id);
                    }
                }
            }
        }
        let meta = match &c.meta {
            Some(m) => {
                let mut s = format!(
                    " version=\"{}\" timestamp=\"{}\" changeset=\"{}\"",
                    m.version,
                    format_timestamp(m.timestamp),
                    m.changeset
                );
                if m.uid != 0 {
                    s.push_str(&format!(" uid=\"{}\"", m.uid));
                    if let Some(u) = &c.user {
                        s.push_str(&format!(" user=\"{}\"", esc(u)));
                    }
                }
                s
            }
            None => String::new(),
        };
        let tags = |t: &overpass::model::Tags| {
            t.iter()
                .map(|(k, v)| format!("\n    <tag k=\"{}\" v=\"{}\"/>", esc(k), esc(v)))
                .collect::<String>()
        };
        match &c.elem {
            Elem::Node(n) => {
                let t = tags(&n.tags);
                write!(
                    w,
                    "  <node id=\"{}\"{} lat=\"{:.7}\" lon=\"{:.7}\"",
                    n.id,
                    meta,
                    n.pos.lat(),
                    n.pos.lon()
                )?;
                if t.is_empty() {
                    writeln!(w, "/>")?
                } else {
                    writeln!(w, ">{t}\n  </node>")?
                }
            }
            Elem::Way(x) => {
                write!(w, "  <way id=\"{}\"{}>", x.id, meta)?;
                for n in &x.nodes {
                    write!(w, "\n    <nd ref=\"{n}\"/>")?;
                }
                writeln!(w, "{}\n  </way>", tags(&x.tags))?;
            }
            Elem::Relation(r) => {
                write!(w, "  <relation id=\"{}\"{}>", r.id, meta)?;
                for m in &r.members {
                    write!(
                        w,
                        "\n    <member type=\"{}\" ref=\"{}\" role=\"{}\"/>",
                        m.mtype.name(),
                        m.id,
                        esc(&m.role)
                    )?;
                }
                writeln!(w, "{}\n  </relation>", tags(&r.tags))?;
            }
        }
        Ok(())
    })?;
    writeln!(w, "</osm>")?;
    Ok(())
}
