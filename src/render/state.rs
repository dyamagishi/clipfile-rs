use super::*;
use std::collections::{BTreeMap, BTreeSet};

/// A named visibility snapshot in palette order. The manager's last state
/// is separate and is never implicitly applied on open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LayerComp {
    /// Stable database key within this document.
    pub id: i64,
    /// Display label, which need not be unique.
    pub name: String,
}

/// Per-render selection. The default uses saved visibility and editable sources.
#[derive(Debug, Clone, Default)]
pub struct RenderState {
    /// Optional named layer comp.
    pub comp: Option<i64>,
    /// Per-layer visibility overrides applied after the comp.
    pub visibility: BTreeMap<i64, bool>,
    /// Permit derived object and glyph rasters when available.
    pub allow_caches: bool,
    /// Exclude draft layers and their subtrees as in a normal PNG export.
    pub omit_drafts: bool,
    /// Omit editable text while preserving any associated balloon outlines.
    pub omit_text: bool,
}

fn invalid(message: &str) -> Error {
    Error::InvalidDocument {
        reason: message.into(),
    }
}

impl Database {
    /// Lists named layer comps without exposing the internal last-state snapshot.
    pub fn layer_comps(&self, limits: Limits) -> Result<Vec<LayerComp>> {
        if self.schema().table("LayerCompManager").is_none() {
            return Ok(vec![]);
        }
        let db = self.connection();
        let (mut id, last): (i64, i64) = db.query_row(
            "SELECT FirstLayerCompIndex,LastStateLayerCompIndex FROM LayerCompManager",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let mut seen = BTreeSet::new();
        let mut result = Vec::new();
        let mut query =
            db.prepare("SELECT CompName,CompNextIndex FROM LayerComp WHERE MainId=?1")?;
        while id != 0 {
            if id == last || !seen.insert(id) || seen.len() as u64 > limits.max_layers() {
                return Err(invalid("invalid layer comp chain"));
            }
            let (name, next) = query.query_row([id], |r| Ok((r.get(0)?, r.get(1)?)))?;
            result.push(LayerComp { id, name });
            id = next;
        }
        Ok(result)
    }
}

fn decode(bytes: &[u8], limits: Limits) -> Result<BTreeMap<[u8; 16], u32>> {
    let bad = || invalid("unsupported layer comp record");
    if bytes.len() < 8 || bytes[..4] != 8u32.to_be_bytes() {
        return Err(bad());
    }
    let count = u32::from_be_bytes(bytes[4..8].try_into().unwrap());
    if u64::from(count) > limits.max_layers() || (bytes.len() - 8) as u64 != 32 * u64::from(count) {
        return Err(bad());
    }
    let mut result = BTreeMap::new();
    for row in bytes[8..].as_chunks::<32>().0 {
        let key = row[8..24].try_into().unwrap();
        let flags = u32::from_be_bytes(row[24..28].try_into().unwrap());
        if row[..8] != [0, 0, 0, 32, 0, 0, 0, 16]
            || row[28..] != [0; 4]
            || flags & !0x771 != 0
            || result.insert(key, flags).is_some()
        {
            return Err(bad());
        }
    }
    Ok(result)
}

impl RenderState {
    pub(super) fn apply(
        &self,
        db: &Database,
        doc: &mut Document,
        canvas: i64,
        limits: Limits,
    ) -> Result<()> {
        let mut changes = BTreeMap::new();
        if let Some(id) = self.comp {
            if !db.layer_comps(limits)?.iter().any(|comp| comp.id == id) {
                return Err(invalid("unknown named layer comp"));
            }
            let bytes: Vec<u8> = db.connection().query_row(
                "SELECT CompLayerInfo FROM LayerComp WHERE MainId=?1 AND length(CompLayerInfo)<=?2",
                params![
                    id,
                    limits
                        .max_layers()
                        .saturating_mul(32)
                        .saturating_add(8)
                        .min(i64::MAX as u64) as i64
                ],
                |r| r.get(0),
            )?;
            let states = decode(&bytes, limits)?;
            let mut query = db.connection().prepare(
                "SELECT MainId,replace(LayerUuid,'-','') FROM Layer
                 WHERE CanvasId=?1 AND LayerUuid IS NOT NULL",
            )?;
            let mut seen = BTreeSet::new();
            let mut rows = query.query([canvas])?;
            while let Some(row) = rows.next()? {
                let key: String = row.get(1)?;
                if key.len() != 32 || !key.bytes().all(|v| v.is_ascii_hexdigit()) {
                    return Err(invalid("invalid layer UUID"));
                }
                let mut uuid = [0; 16];
                for (i, v) in uuid.iter_mut().enumerate() {
                    *v = u8::from_str_radix(&key[i * 2..i * 2 + 2], 16)
                        .map_err(|_| invalid("invalid layer UUID"))?;
                }
                if !seen.insert(uuid) {
                    return Err(invalid("duplicate layer UUID"));
                }
                if let Some(flags) = states.get(&uuid) {
                    changes.insert(row.get(0)?, (flags & 1 != 0, Some(flags & 16 != 0)));
                }
            }
        }
        for (&id, &visible) in &self.visibility {
            changes.entry(id).or_insert((visible, None)).0 = visible;
        }
        if self.omit_drafts && db.schema().has_column("Layer", "OutputAttribute") {
            let mut q = db
                .connection()
                .prepare("SELECT MainId FROM Layer WHERE CanvasId=?1 AND (OutputAttribute=1 OR (LayerType=800 AND OutputAttribute=3) OR (LayerType=513 AND OutputAttribute=2))")?;
            for id in q.query_map([canvas], |r| r.get::<_, i64>(0))? {
                changes.insert(id?, (false, None));
            }
        }
        doc.override_visibility(canvas, &changes)
    }
}

impl<R: Read + Seek> ClipFile<R> {
    /// Render a selected visibility state, validating active layers only.
    /// No changes are written to the file or its database.
    pub fn render_state(
        &mut self,
        canvas: i64,
        options: RenderOptions,
        state: &RenderState,
        fonts: Option<&crate::FontDatabase>,
    ) -> Result<CanvasRender> {
        let db = self.open_database()?;
        self.render_with_database_and_fonts(&db, canvas, options, fonts.cloned(), Some(state))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn comp_records_are_bounded_and_identity_is_unique() {
        let mut bytes = Vec::new();
        for word in [8u32, 1, 32, 16, 0, 0, 0, 7, 0x671, 0] {
            bytes.extend(word.to_be_bytes());
        }
        let limits = Limits::default();
        assert_eq!(decode(&bytes, limits).unwrap().len(), 1);
        assert!(decode(&bytes, limits.with_max_layers(0)).is_err());
        assert!(decode(&bytes[..39], limits).is_err());
        bytes[7] = 2;
        bytes.extend_from_within(8..);
        assert!(decode(&bytes, limits).is_err());
    }
}
