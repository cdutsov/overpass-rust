//! Streaming reader for OSM XML (`.osm`) and OsmChange (`.osc`) files.

use super::{Change, Elem};
use crate::geo::{Pt, Rect};
use crate::model::*;
use anyhow::{Context, Result, bail};
use quick_xml::events::{BytesStart, Event};
use std::io::BufRead;

#[derive(Default)]
struct Pending {
    kind: u8, // 0 none, 1 node, 2 way, 3 relation
    id: Id,
    lat: f64,
    lon: f64,
    tags: Vec<(String, String)>,
    nodes: Vec<Id>,
    members: Vec<Member>,
    meta: Option<Meta>,
    user: Option<String>,
    /// `visible="false"`.
    deleted: bool,
    /// Why the element cannot be read (a number that does not parse, an
    /// unknown member type).
    bad: Option<String>,
    /// Why the position of a node cannot be read (only matters when the
    /// node is not deleted).
    bad_pos: Option<String>,
}

fn attr_str(e: &BytesStart, name: &[u8]) -> Result<Option<String>> {
    for a in e.attributes() {
        let a = a?;
        if a.key.as_ref() == name {
            return Ok(Some(a.unescape_value()?.into_owned()));
        }
    }
    Ok(None)
}

fn parse_head(e: &BytesStart, p: &mut Pending) -> Result<()> {
    let mut meta = Meta::default();
    let mut has_meta = false;
    for a in e.attributes() {
        let a = a?;
        let v = a.unescape_value()?;
        match a.key.as_ref() {
            b"id" => match v.parse() {
                Ok(id) => p.id = id,
                Err(_) => p.bad = Some(format!("bad id {v}")),
            },
            b"lat" => match v.parse() {
                Ok(x) => p.lat = x,
                Err(_) => p.bad_pos = Some(format!("bad lat {v}")),
            },
            b"lon" => match v.parse() {
                Ok(x) => p.lon = x,
                Err(_) => p.bad_pos = Some(format!("bad lon {v}")),
            },
            b"version" => {
                meta.version = v.parse().unwrap_or(0);
                has_meta = true;
            }
            b"timestamp" => {
                meta.timestamp = parse_timestamp(&v).unwrap_or(0);
                has_meta = true;
            }
            b"changeset" => {
                meta.changeset = v.parse().unwrap_or(0);
                has_meta = true;
            }
            b"uid" => {
                meta.uid = v.parse().unwrap_or(0);
                has_meta = true;
            }
            b"user" => p.user = Some(v.into_owned()),
            // History files mark deleted versions.
            b"visible" => p.deleted = &*v == "false",
            _ => {}
        }
    }
    p.meta = has_meta.then_some(meta);
    if p.kind == 1
        && (!e.attributes().flatten().any(|a| a.key.as_ref() == b"lat")
            || !e.attributes().flatten().any(|a| a.key.as_ref() == b"lon"))
    {
        p.bad_pos.get_or_insert_with(|| "no lat or lon".into());
    }
    Ok(())
}

/// Read an OSM or OsmChange file and hand changes to `sink` in order. An
/// element that cannot be read fails the whole file.
pub fn read<R: BufRead>(input: R, sink: impl FnMut(Change) -> Result<()>) -> Result<()> {
    read_mode(input, false, false, sink, None)
}

/// `read` for replication diffs. `osc`: the input must be one complete
/// `<osmChange>` document, so that a cut or foreign file (an error page)
/// fails instead of being taken as a diff with fewer changes. With `skip`,
/// an element that cannot be read goes there with the reason, and the rest
/// of the file is applied: one bad element must not stop the updates.
pub fn read_with<R: BufRead>(
    input: R,
    osc: bool,
    sink: impl FnMut(Change) -> Result<()>,
    skip: Option<&mut dyn FnMut(String)>,
) -> Result<()> {
    read_mode(input, osc, false, sink, skip)
}

pub fn read_history<R: BufRead>(input: R, sink: impl FnMut(Change) -> Result<()>) -> Result<()> {
    read_mode(input, false, true, sink, None)
}

fn read_mode<R: BufRead>(
    input: R,
    osc: bool,
    history: bool,
    sink: impl FnMut(Change) -> Result<()>,
    skip: Option<&mut dyn FnMut(String)>,
) -> Result<()> {
    let mut doc = Doc {
        history,
        sink,
        skip,
        root: None,
        closed: false,
        delete: false,
        p: Pending::default(),
    };
    let mut reader = quick_xml::Reader::from_reader(input);
    reader.config_mut().trim_text(true);
    let mut buf = Vec::new();
    loop {
        let ev = reader
            .read_event_into(&mut buf)
            .with_context(|| format!("XML error at byte {}", reader.buffer_position()))?;
        match ev {
            Event::Start(ref e) | Event::Empty(ref e) => {
                doc.start(e, matches!(ev, Event::Empty(_)))?
            }
            Event::End(ref e) => doc.end(e.name().as_ref())?,
            Event::Eof => return doc.check_root(osc),
            _ => {}
        }
        buf.clear();
    }
}

/// A file while it is read.
struct Doc<'a, S> {
    history: bool,
    sink: S,
    skip: Option<&'a mut dyn FnMut(String)>,
    root: Option<Vec<u8>>,
    /// The root element has ended.
    closed: bool,
    /// Inside `<delete>`.
    delete: bool,
    p: Pending,
}

impl<S: FnMut(Change) -> Result<()>> Doc<'_, S> {
    fn start(&mut self, e: &BytesStart, empty: bool) -> Result<()> {
        if self.root.is_none() {
            self.root = Some(e.name().as_ref().to_vec());
            self.closed = empty;
        }
        match e.name().as_ref() {
            b"node" => self.element(1, e, empty),
            b"way" => self.element(2, e, empty),
            b"relation" => self.element(3, e, empty),
            b"create" | b"modify" | b"delete" => {
                self.delete = e.name().as_ref() == b"delete";
                Ok(())
            }
            _ => self.p.add(e),
        }
    }

    fn element(&mut self, kind: u8, e: &BytesStart, empty: bool) -> Result<()> {
        self.p = Pending {
            kind,
            ..Default::default()
        };
        parse_head(e, &mut self.p)?;
        if empty { self.emit() } else { Ok(()) }
    }

    fn end(&mut self, name: &[u8]) -> Result<()> {
        if self.root.as_deref() == Some(name) {
            self.closed = true;
        }
        match name {
            b"node" | b"way" | b"relation" if self.p.kind != 0 => self.emit()?,
            b"delete" => self.delete = false,
            _ => {}
        }
        Ok(())
    }

    fn emit(&mut self) -> Result<()> {
        match (
            finish(&mut self.p, self.delete, self.history),
            &mut self.skip,
        ) {
            (Ok(Some(c)), _) => (self.sink)(c),
            (Ok(None), _) => Ok(()),
            (Err(e), Some(skip)) => {
                skip(format!("{e:#}"));
                Ok(())
            }
            (Err(e), None) => Err(e),
        }
    }

    fn check_root(&self, osc: bool) -> Result<()> {
        match self.root.as_deref() {
            _ if !osc => Ok(()),
            Some(b"osmChange") if self.closed => Ok(()),
            Some(b"osmChange") => bail!("the diff ends before </osmChange>"),
            Some(r) => bail!(
                "not an OsmChange file (root element <{}>)",
                String::from_utf8_lossy(r)
            ),
            None => bail!("empty diff"),
        }
    }
}

impl Pending {
    /// Adds a tag, a node of a way or a member of a relation.
    fn add(&mut self, e: &BytesStart) -> Result<()> {
        match (e.name().as_ref(), self.kind) {
            (b"tag", 1..=3) => {
                let k = attr_str(e, b"k")?.unwrap_or_default();
                let v = attr_str(e, b"v")?.unwrap_or_default();
                self.tags.push((k, v));
            }
            (b"nd", 2) => {
                if let Some(r) = attr_str(e, b"ref")? {
                    match r.parse() {
                        Ok(n) => self.nodes.push(n),
                        Err(_) => self.bad = Some(format!("bad nd ref {r}")),
                    }
                }
            }
            (b"member", 3) => self.add_member(e)?,
            _ => {}
        }
        Ok(())
    }

    fn add_member(&mut self, e: &BytesStart) -> Result<()> {
        let t = attr_str(e, b"type")?.unwrap_or_default();
        let r = attr_str(e, b"ref")?.unwrap_or_default();
        let role = attr_str(e, b"role")?.unwrap_or_default();
        match (ElemType::from_name(&t), r.parse()) {
            (Some(mtype), Ok(id)) if mtype != ElemType::Area => self.members.push(Member {
                mtype,
                id,
                role: role.into(),
            }),
            _ => self.bad = Some(format!("bad member {t} {r}")),
        }
        Ok(())
    }
}

/// None for a node version of a history file with invalid coordinates.
fn finish(p: &mut Pending, delete: bool, history: bool) -> Result<Option<Change>> {
    let delete = delete || (p.deleted && history);
    let tags = Tags::from_pairs(std::mem::take(&mut p.tags));
    let kind = p.kind;
    p.kind = 0;
    let what = ["", "node", "way", "relation"][kind as usize];
    let bad_pos = p.bad_pos.take();
    if let Some(b) = p.bad.take() {
        bail!("{what} {}: {b}", p.id);
    }
    if kind == 1 && !delete {
        if history
            && crate::update::skip_history_pos(
                if bad_pos.is_some() { f64::NAN } else { p.lat },
                p.lon,
            )
        {
            return Ok(None);
        }
        if let Some(b) = bad_pos {
            bail!("{what} {}: {b}", p.id);
        }
        crate::update::check_coordinates(p.id, p.lat, p.lon)?;
    }
    let elem = match kind {
        1 => Elem::Node(Node {
            id: p.id,
            pos: Pt::from_ll(p.lat, p.lon),
            tags,
            expires: crate::model::NOW,
        }),
        2 => Elem::Way(Way {
            id: p.id,
            nodes: std::mem::take(&mut p.nodes),
            tags,
            bbox: Rect::EMPTY,
            missing: false,
            expires: crate::model::NOW,
        }),
        _ => Elem::Relation(Relation {
            id: p.id,
            members: std::mem::take(&mut p.members),
            tags,
            bbox: Rect::EMPTY,
            spatial: false,
            expires: crate::model::NOW,
        }),
    };
    Ok(Some(Change {
        elem,
        delete,
        meta: p.meta.take(),
        user: p.user.take(),
    }))
}
#[cfg(test)]
mod tests {
    use super::*;

    const FILE: &str = r#"<osm version="0.6">
<node id="7" version="1" timestamp="2007-01-01T00:00:00Z" lat="83.45" lon="214.75"><tag k="a" v="1"/></node>
<node id="7" version="2" timestamp="2008-01-01T00:00:00Z" lat="47.0" lon="8.0"/>
</osm>"#;

    #[test]
    fn invalid_coordinates_left_out_of_history() {
        let mut got = Vec::new();
        read_history(FILE.as_bytes(), |c| {
            got.push(c.meta.map(|m| m.version));
            Ok(())
        })
        .unwrap();
        assert_eq!(got, vec![Some(2)]);
        assert!(read(FILE.as_bytes(), |_| Ok(())).is_err());
    }
}
