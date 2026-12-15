//! Composite types: collections (VARRAY, nested table), records (CLASS,
//! PLTYPE_RECORD) and arrays (ARRAY, SARRAY), laid out as in go-dm
//! (zzp.go TypeDescriptor.unpack, zzo.go TypeData.bytesTo* / *ToBytes).
//!
//! A composite column appears in the column descriptors as type BLOB with
//! scale 5 (see [`is_complex_type`]); its descriptor is followed by a
//! [`TypeDescriptor`] describing the element / field types. The cell holds a
//! LOB head: small values are in-row, large ones are an out-of-row locator.
//! The LOB payload is the serialized object:
//!
//! ```text
//!   0  u32   magic (OBJECT_BLOB_MAGIC)
//!   4  i32   embedded descriptor length (check descriptor, see below)
//!      …     embedded descriptor
//!   object (CLASS kinds only — exist flag, then collection or fields)
//! ```
//!
//! A composite **parameter** carries the object bytes without the magic
//! header: a composite column is bound as BLOB with the whole payload above
//! ([`encode_object_blob`]), a procedure parameter typed CLASS / RECORD is
//! bound as the bare object ([`encode_object`]).
//!
//! Object layouts:
//! ```text
//!   CLASS collection:   u8 exist (1 = reference: i32 id of an earlier object),
//!                       4 reserved, u16 collection type, u16 element type,
//!                       i32 count, count × value
//!   CLASS object:       u8 exist, 4 reserved, one value per field
//!   ARRAY:              5 × i32 (buf len, item count, item size, object
//!                       count, string count), (object + string count) × i32
//!                       offsets, item count × value
//!   SARRAY:             i32 buf len, i32 item count, item count × value
//!   PLTYPE_RECORD:      i32 buf len, one value per field
//!   value:
//!      u8 reserved, u8 null flag (bit 0 clear = NULL), then for scalars
//!      u16 length (0xFFFE = NULL, 0xFFFF = length follows as i32) and the
//!      bytes (BOOLEAN: the flag byte itself; BLOB / CLOB: i32 length + bytes);
//!      composites recurse into their object layout
//! ```
//!
//! The embedded "check descriptor" is a compact form of the TypeDescriptor:
//! `u16 type` then `u16 precision, u16 scale` for scalars (zeros for BLOB),
//! `i32 length` + element for arrays, `u8 is-collection` + either
//! `u16 kind, i32 max count` + element or `u16 field count` + fields for CLASS,
//! `u16 field count` + fields for PLTYPE_RECORD.

use crate::encoding::{decode_from_server, encode_to_server, ServerEncoding};
use crate::DmValue;

/// Wire type code: ARRAY.
pub const ARRAY: i32 = 117;
/// Wire type code: CLASS.
pub const CLASS: i32 = 119;
/// Wire type code: PLTYPE_RECORD.
pub const PLTYPE_RECORD: i32 = 121;
/// Wire type code: SARRAY.
pub const SARRAY: i32 = 122;
/// Scale of the BLOB column that carries a composite value.
pub const COMPLEX_SCALE: i32 = 5;
/// Leading word of a serialized composite stored in a BLOB (go-dm
/// OBJ_BLOB_MAGIC).
pub const OBJECT_BLOB_MAGIC: u32 = 78_111_999;

/// Stand-in for the wire type of a composite column (BLOB, scale 5) in
/// [`encode_object`].
pub const OBJECT_BLOB: i32 = 12;

// Scalar wire type codes used by the (de)serializers.
const CHAR: i32 = 0;
const VARCHAR2: i32 = 1;
const VARCHAR: i32 = 2;
const BIT: i32 = 3;
const TINYINT: i32 = 5;
const SMALLINT: i32 = 6;
const INT: i32 = 7;
const BIGINT: i32 = 8;
const DECIMAL: i32 = 9;
const REAL: i32 = 10;
const DOUBLE: i32 = 11;
const BLOB: i32 = 12;
const BOOLEAN: i32 = 13;
const DATE: i32 = 14;
const TIME: i32 = 15;
const DATETIME: i32 = 16;
const BINARY: i32 = 17;
const VARBINARY: i32 = 18;
const CLOB: i32 = 19;
const INTERVAL_YM: i32 = 20;
const INTERVAL_DT: i32 = 21;
const TIME_TZ: i32 = 22;
const DATETIME_TZ: i32 = 23;
const XDEC_INT32: i32 = 24;
const XDEC_INT64: i32 = 25;
const DATETIME2: i32 = 26;
const DATETIME2_TZ: i32 = 27;

/// go-dm isComplexType (zzn.go:205).
pub fn is_complex_type(type_code: i32, scale: i32) -> bool {
    (type_code == BLOB && scale == COMPLEX_SCALE)
        || matches!(type_code, ARRAY | SARRAY | CLASS | PLTYPE_RECORD)
}

/// Collection kinds of a CLASS whose object id is 4.
pub mod collection {
    /// Variable-length array (`AS VARRAY(n) OF …`).
    pub const VARRAY: u16 = 1;
    /// Nested table (`AS TABLE OF …`).
    pub const NESTED_TABLE: u16 = 2;
    /// Index table (not supported by the driver).
    pub const INDEX_TABLE: u16 = 3;
}

/// What a [`TypeDescriptor`] describes.
#[derive(Debug, Clone, PartialEq)]
pub enum TypeKind {
    /// A base type: wire type code with precision and scale.
    Scalar { type_code: i32, precision: i32, scale: i32 },
    /// ARRAY / SARRAY of `element`; `max_len` is the static length of an
    /// SARRAY (0 for ARRAY).
    Array { type_code: i32, max_len: i32, element: Box<TypeDescriptor> },
    /// A CLASS collection (object id 4): VARRAY or nested table.
    Collection { collection_type: u16, max_count: i32, element: Box<TypeDescriptor> },
    /// A record: CLASS ([`CLASS`]) or PLTYPE_RECORD ([`PLTYPE_RECORD`]) with
    /// named-type fields.
    Struct { type_code: i32, fields: Vec<TypeDescriptor> },
}

/// Server identity of a composite type (go-dm TypeDescriptor m_objId …).
/// Written back verbatim when a descriptor is bound with a parameter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ObjectIds {
    /// 4 for a collection (VARRAY / nested table), the class id otherwise.
    pub obj_id: i32,
    pub obj_version: i32,
    /// Outer class id of a collection: the bind precision of a composite
    /// BLOB parameter.
    pub outer_id: i32,
    pub outer_ver: i32,
    pub sub_id: i32,
}

/// Type descriptor of a composite column or parameter.
#[derive(Debug, Clone, PartialEq)]
pub struct TypeDescriptor {
    /// Type name as declared (e.g. `DM_RT_INT_ARR`); empty for scalars.
    pub name: String,
    pub kind: TypeKind,
    /// Object identity; zeros for scalars.
    pub ids: ObjectIds,
}

impl TypeDescriptor {
    /// Unpack a descriptor from the wire, advancing `cur` (go-dm
    /// zzp.go:366-488). `None` when the bytes are truncated or malformed.
    pub fn unpack(payload: &[u8], cur: &mut usize, encoding: ServerEncoding) -> Option<Self> {
        let type_code = rd_i32(payload, cur)?;
        match type_code {
            ARRAY | SARRAY => {
                let name = rd_str(payload, cur, encoding)?;
                skip(payload, cur, 8)?; // sch id, pack id
                let obj_id = rd_i32(payload, cur)?;
                let obj_version = rd_i32(payload, cur)?;
                let max_len = rd_i32(payload, cur)?;
                let element = Self::unpack(payload, cur, encoding)?;
                Some(Self {
                    name,
                    ids: ObjectIds { obj_id, obj_version, ..ObjectIds::default() },
                    kind: TypeKind::Array {
                        type_code,
                        max_len: if type_code == ARRAY { 0 } else { max_len },
                        element: Box::new(element),
                    },
                })
            }
            CLASS => {
                let name = rd_str(payload, cur, encoding)?;
                skip(payload, cur, 8)?; // sch id, pack id
                let obj_id = rd_i32(payload, cur)?;
                let obj_version = rd_i32(payload, cur)?;
                if obj_id == 4 {
                    let outer_id = rd_i32(payload, cur)?;
                    let outer_ver = rd_i32(payload, cur)?;
                    let sub_id = rd_u16(payload, cur)? as i32;
                    let collection_type = rd_u16(payload, cur)?;
                    if !matches!(collection_type, collection::VARRAY | collection::NESTED_TABLE) {
                        return None; // index tables are not supported
                    }
                    let max_count = rd_i32(payload, cur)?;
                    let element = Self::unpack(payload, cur, encoding)?;
                    Some(Self {
                        name,
                        ids: ObjectIds { obj_id, obj_version, outer_id, outer_ver, sub_id },
                        kind: TypeKind::Collection {
                            collection_type,
                            max_count,
                            element: Box::new(element),
                        },
                    })
                } else {
                    let mut fields = Vec::new();
                    for _ in 0..rd_u16(payload, cur)? {
                        fields.push(Self::unpack(payload, cur, encoding)?);
                    }
                    Some(Self {
                        name,
                        ids: ObjectIds { obj_id, obj_version, ..ObjectIds::default() },
                        kind: TypeKind::Struct { type_code: CLASS, fields },
                    })
                }
            }
            PLTYPE_RECORD => {
                let name = rd_str(payload, cur, encoding)?;
                skip(payload, cur, 8)?; // sch id, pack id
                let obj_id = rd_i32(payload, cur)?;
                let obj_version = rd_i32(payload, cur)?;
                let mut fields = Vec::new();
                for _ in 0..rd_u16(payload, cur)? {
                    fields.push(Self::unpack(payload, cur, encoding)?);
                }
                Some(Self {
                    name,
                    ids: ObjectIds { obj_id, obj_version, ..ObjectIds::default() },
                    kind: TypeKind::Struct { type_code: PLTYPE_RECORD, fields },
                })
            }
            _ => {
                let precision = rd_i32(payload, cur)?;
                let scale = rd_i32(payload, cur)?;
                Some(Self {
                    name: String::new(),
                    ids: ObjectIds::default(),
                    kind: TypeKind::Scalar { type_code, precision, scale },
                })
            }
        }
    }

    /// The wire type code of a scalar descriptor.
    pub fn scalar_type_code(&self) -> Option<i32> {
        match &self.kind {
            TypeKind::Scalar { type_code, .. } => Some(*type_code),
            _ => None,
        }
    }

    /// The wire type code this descriptor stands for (go-dm getDType): the
    /// scalar code, ARRAY / SARRAY / CLASS / PLTYPE_RECORD, or CLASS for a
    /// collection.
    pub fn dtype(&self) -> i32 {
        match &self.kind {
            TypeKind::Scalar { type_code, .. }
            | TypeKind::Array { type_code, .. }
            | TypeKind::Struct { type_code, .. } => *type_code,
            TypeKind::Collection { .. } => CLASS,
        }
    }

    /// The descriptor as a BIND message carries it for a CLASS / RECORD /
    /// ARRAY parameter (go-dm packClass / packRecord / packArray,
    /// zzp.go:227-357): the wire form without the schema and package ids.
    /// Empty for a scalar.
    pub fn pack(&self, encoding: ServerEncoding) -> Vec<u8> {
        let mut out = Vec::new();
        self.write_pack(&mut out, encoding);
        out
    }

    /// Length of [`Self::pack`] — the precision a BIND descriptor reports
    /// for a CLASS / RECORD / ARRAY parameter (go-dm getPack*Size).
    pub fn pack_len(&self, encoding: ServerEncoding) -> i32 {
        let name = encode_to_server(encoding, &self.name).len();
        let len = match &self.kind {
            TypeKind::Scalar { .. } => 12,
            TypeKind::Array { element, .. } => 18 + name + element.pack_len(encoding) as usize,
            // a CLASS descriptor names the type only: no fields, no element
            TypeKind::Collection { .. } => 24 + name,
            TypeKind::Struct { type_code: CLASS, .. } => 14 + name,
            TypeKind::Struct { fields, .. } => {
                16 + name + fields.iter().map(|f| f.pack_len(encoding) as usize).sum::<usize>()
            }
        };
        len as i32
    }

    /// The precision a BIND descriptor reports for a parameter of this type
    /// (go-dm zq.go dm_build_624): the packed size for CLASS / RECORD / ARRAY,
    /// the object id — or the outer id of a collection — for a composite
    /// stored as BLOB, the server's precision otherwise.
    pub fn bind_precision(&self, type_code: i32, scale: i32, encoding: ServerEncoding) -> Option<i32> {
        Some(match type_code {
            CLASS | PLTYPE_RECORD | ARRAY | SARRAY => self.pack_len(encoding),
            BLOB if scale == COMPLEX_SCALE => {
                if self.ids.obj_id == 4 {
                    self.ids.outer_id
                } else {
                    self.ids.obj_id
                }
            }
            _ => return None,
        })
    }

    fn write_pack(&self, out: &mut Vec<u8>, encoding: ServerEncoding) {
        match &self.kind {
            TypeKind::Scalar { type_code, precision, scale } => {
                put_i32(out, *type_code);
                put_i32(out, *precision);
                put_i32(out, *scale);
            }
            TypeKind::Array { type_code, max_len, element } => {
                put_i32(out, *type_code);
                put_name(out, &self.name, encoding);
                put_i32(out, self.ids.obj_id);
                put_i32(out, self.ids.obj_version);
                put_i32(out, *max_len);
                element.write_pack(out, encoding);
            }
            TypeKind::Collection { .. } => {
                put_i32(out, CLASS);
                put_name(out, &self.name, encoding);
                put_i32(out, self.ids.obj_id);
                put_i32(out, self.ids.obj_version);
                put_i32(out, self.ids.outer_id);
                put_i32(out, self.ids.outer_ver);
                put_u16(out, self.ids.sub_id as u16);
            }
            TypeKind::Struct { type_code: CLASS, .. } => {
                put_i32(out, CLASS);
                put_name(out, &self.name, encoding);
                put_i32(out, self.ids.obj_id);
                put_i32(out, self.ids.obj_version);
            }
            TypeKind::Struct { fields, .. } => {
                put_i32(out, PLTYPE_RECORD);
                put_name(out, &self.name, encoding);
                put_i32(out, self.ids.obj_id);
                put_i32(out, self.ids.obj_version);
                put_u16(out, fields.len() as u16);
                for field in fields {
                    field.write_pack(out, encoding);
                }
            }
        }
    }

    /// The compact descriptor embedded in a serialized composite (go-dm
    /// makeChkDesc, zzp.go:584-745).
    pub fn check_descriptor(&self) -> Vec<u8> {
        let mut out = Vec::new();
        self.write_check_descriptor(&mut out);
        out
    }

    fn write_check_descriptor(&self, out: &mut Vec<u8>) {
        match &self.kind {
            TypeKind::Scalar { type_code, precision, scale } => {
                let (precision, scale) = if *type_code == BLOB { (0, 0) } else { (*precision, *scale) };
                put_u16(out, self.dtype() as u16);
                put_u16(out, precision as u16);
                put_u16(out, scale as u16);
            }
            TypeKind::Array { max_len, element, .. } => {
                put_u16(out, ARRAY as u16);
                put_i32(out, *max_len);
                element.write_check_descriptor(out);
            }
            TypeKind::Collection { collection_type, max_count, element } => {
                put_u16(out, CLASS as u16);
                out.push(1);
                put_u16(out, *collection_type);
                put_i32(out, *max_count);
                element.write_check_descriptor(out);
            }
            TypeKind::Struct { type_code, fields } => {
                put_u16(out, *type_code as u16);
                if *type_code == CLASS {
                    out.push(0);
                }
                put_u16(out, fields.len() as u16);
                for field in fields {
                    field.write_check_descriptor(out);
                }
            }
        }
    }
}

/// Decode a serialized composite value (the LOB payload of a composite
/// column) with its column's type descriptor (go-dm objBlobToObj).
pub fn decode_object_blob(blob: &[u8], desc: &TypeDescriptor, encoding: ServerEncoding) -> Option<DmValue> {
    if blob.len() < 8 {
        return None;
    }
    let desc_len = rd_i32(blob, &mut 4)? as usize;
    let mut off = 8 + desc_len;
    if off > blob.len() {
        return None;
    }
    read_object(blob, &mut off, desc, encoding, &mut Vec::new())
}

/// Serialize a composite for a parameter whose server type is BLOB with
/// scale 5 — a composite table column (go-dm toBytesFromDmArray /
/// toBytesFromDmStruct): magic, embedded check descriptor, object. `None`
/// when `value` does not fit `desc`.
///
/// `db_timezone` (minutes) is written into *_TZ element values.
pub fn encode_object_blob(
    value: &DmValue,
    desc: &TypeDescriptor,
    db_timezone: i16,
    encoding: ServerEncoding,
) -> Option<Vec<u8>> {
    let check = desc.check_descriptor();
    let mut out = Vec::with_capacity(8 + check.len());
    out.extend_from_slice(&OBJECT_BLOB_MAGIC.to_le_bytes());
    out.extend_from_slice(&(check.len() as i32).to_le_bytes());
    out.extend_from_slice(&check);
    out.extend_from_slice(&encode_object(value, desc, db_timezone, encoding, OBJECT_BLOB)?);
    Some(out)
}

/// Serialize a composite for a parameter of wire type `bind_type` (go-dm
/// fromArray / fromStruct): the bare object in the layout that type calls
/// for — a collection is `[0][i32 total][u16 kind][u16 element type][i32
/// count][values]`, an ARRAY the offset form, an SARRAY the length form, a
/// CLASS object `[0][i32 total][fields]` and a RECORD `[i32 total][fields]`.
/// `OBJECT_BLOB` picks by the descriptor's own kind (a composite column).
pub fn encode_object(
    value: &DmValue,
    desc: &TypeDescriptor,
    db_timezone: i16,
    encoding: ServerEncoding,
    bind_type: i32,
) -> Option<Vec<u8>> {
    match value {
        DmValue::Array { items, .. } => {
            let sarray = matches!(desc.kind, TypeKind::Array { type_code: SARRAY, .. });
            let short_form = match bind_type {
                SARRAY => true,
                OBJECT_BLOB => sarray,
                _ => false,
            };
            let collection = matches!(desc.kind, TypeKind::Collection { .. })
                || (matches!(desc.kind, TypeKind::Array { .. }) && desc.ids.obj_id == 4);
            match (&desc.kind, collection, short_form) {
                (TypeKind::Collection { collection_type, max_count, element }, true, _) => {
                    if *max_count > 0 && items.len() as i64 > i64::from(*max_count) {
                        return None;
                    }
                    let bodies = encode_items(items, std::slice::from_ref(element), db_timezone, encoding)?;
                    // go-dm ctlnToBytes
                    let total = 13 + bodies.iter().map(Vec::len).sum::<usize>();
                    let mut out = Vec::with_capacity(total);
                    out.push(0);
                    put_i32(&mut out, total as i32);
                    put_u16(&mut out, *collection_type);
                    put_u16(&mut out, element.dtype() as u16);
                    put_i32(&mut out, items.len() as i32);
                    out.extend_from_slice(&bodies.concat());
                    Some(out)
                }
                (TypeKind::Array { max_len, element, .. }, collection, short_form) => {
                    let bodies = encode_items(items, std::slice::from_ref(element), db_timezone, encoding)?;
                    let data_len: usize = bodies.iter().map(Vec::len).sum();
                    let mut out = Vec::with_capacity(data_len + 20);
                    if short_form {
                        // go-dm sarrayToBytes
                        put_i32(&mut out, (8 + data_len) as i32);
                        put_i32(&mut out, *max_len);
                    } else {
                        // go-dm arrayToBytes: item size and the object /
                        // string offsets of a locally built array are zero
                        put_i32(&mut out, (20 + data_len) as i32);
                        put_i32(&mut out, items.len() as i32);
                        put_i32(&mut out, 0);
                        put_i32(&mut out, i32::from(collection));
                        put_i32(&mut out, 0);
                        let _ = collection;
                    }
                    out.extend_from_slice(&bodies.concat());
                    Some(out)
                }
                _ => None,
            }
        }
        DmValue::Struct { fields: values, .. } => {
            let TypeKind::Struct { fields, .. } = &desc.kind else {
                return None;
            };
            if fields.len() != values.len() {
                return None;
            }
            let record = match bind_type {
                PLTYPE_RECORD => true,
                CLASS => false,
                OBJECT_BLOB => desc.dtype() == PLTYPE_RECORD,
                _ => false,
            };
            let bodies = encode_items(values, fields, db_timezone, encoding)?;
            let data_len: usize = bodies.iter().map(Vec::len).sum();
            let mut out = Vec::with_capacity(data_len + 8);
            if record {
                // go-dm recordToBytes
                put_i32(&mut out, (4 + data_len) as i32);
            } else {
                // go-dm structToBytes
                out.push(0);
                put_i32(&mut out, (5 + data_len) as i32);
            }
            out.extend_from_slice(&bodies.concat());
            Some(out)
        }
        _ => None,
    }
}

/// `items` each serialized for its descriptor: `descs` holds either one
/// descriptor (the element type of a collection / array) or one per item
/// (the fields of a record).
fn encode_items(
    items: &[DmValue],
    descs: &[TypeDescriptor],
    db_timezone: i16,
    encoding: ServerEncoding,
) -> Option<Vec<Vec<u8>>> {
    items
        .iter()
        .enumerate()
        .map(|(i, item)| {
            let desc = if descs.len() == 1 && items.len() != 1 { &descs[0] } else { descs.get(i)? };
            encode_value(item, desc, db_timezone, encoding)
        })
        .collect()
}

/// Serialize one element / field value (go-dm typeDataToBytes).
fn encode_value(
    value: &DmValue,
    desc: &TypeDescriptor,
    db_timezone: i16,
    encoding: ServerEncoding,
) -> Option<Vec<u8>> {
    match value {
        DmValue::Null => return Some(vec![0, 0]),
        DmValue::LobLocator(_) => return None,
        _ => {}
    }
    match &desc.kind {
        TypeKind::Scalar { type_code, .. } => match *type_code {
            BOOLEAN => Some(vec![0, u8::from(bool_of(value)?)]),
            BLOB | CLOB => {
                let mut out = vec![0, 1];
                put_i32(&mut out, 0);
                let data = scalar_bytes(value, *type_code, db_timezone, encoding)?;
                let len = data.len() as i32;
                out[2..6].copy_from_slice(&len.to_le_bytes());
                out.extend(data);
                Some(out)
            }
            _ => {
                let data = scalar_bytes(value, *type_code, db_timezone, encoding)?;
                let mut out = vec![0, 1];
                put_u16(&mut out, data.len() as u16);
                out.extend(data);
                Some(out)
            }
        },
        // nested composite
        _ => {
            let mut out = vec![0, 1];
            out.extend(encode_object(value, desc, db_timezone, encoding, desc.dtype())?);
            Some(out)
        }
    }
}

/// Decode the OUT value of a composite procedure parameter (go-dm
/// u.go:1655-1680): collections and CLASS objects answer in the object form
/// (exist flag first, `bytesToObj`), arrays, static arrays and records in
/// their bare layout (`bytesToArray` / `bytesToSArray` / `bytesToRecord`).
pub fn decode_out_param(data: &[u8], desc: &TypeDescriptor, encoding: ServerEncoding) -> Option<DmValue> {
    let mut off = 0;
    let mut refs = Vec::new();
    match &desc.kind {
        TypeKind::Collection { .. } | TypeKind::Struct { type_code: CLASS, .. } => {
            read_object(data, &mut off, desc, encoding, &mut refs)
        }
        _ => read_composite(data, &mut off, desc, encoding, &mut refs),
    }
}

/// `TYPE(value,value,…)` — the text form DM renders for composite columns
/// (unqualified type name, `NULL` for null elements, no spaces); `None` for
/// values that are not composites.
pub fn complex_text(value: &DmValue) -> Option<String> {
    let (name, items) = match value {
        DmValue::Array { type_name, items } => (type_name, items),
        DmValue::Struct { type_name, fields } => (type_name, fields),
        _ => return None,
    };
    let rendered: Vec<String> = items.iter().map(item_text).collect();
    Some(format!("{name}({})", rendered.join(",")))
}

fn item_text(value: &DmValue) -> String {
    if let Some(text) = complex_text(value) {
        return text;
    }
    match value {
        DmValue::Null => "NULL".to_string(),
        DmValue::Boolean(b) => b.to_string(),
        DmValue::TinyInt(v) => v.to_string(),
        DmValue::SmallInt(v) => v.to_string(),
        DmValue::Int(v) => v.to_string(),
        DmValue::BigInt(v) => v.to_string(),
        DmValue::Float(v) => v.to_string(),
        DmValue::Double(v) => v.to_string(),
        DmValue::Text(s) => s.clone(),
        DmValue::Decimal(d) => d.to_string(),
        DmValue::Date(d) => d.to_string(),
        DmValue::Time(t) => t.to_string(),
        DmValue::Timestamp(ts) => ts.to_string(),
        DmValue::IntervalYm(i) => i.to_string(),
        DmValue::IntervalDs(i) => i.to_string(),
        DmValue::Bytea(b) => b.iter().map(|x| format!("{x:02X}")).collect(),
        DmValue::LobLocator(_) => String::new(),
        DmValue::Array { .. } | DmValue::Struct { .. } => String::new(),
    }
}

/// Decode a CLASS object: exist flag, then a collection or one value per
/// field (go-dm bytesToObj). `refs` holds the objects decoded so far in the
/// payload, in the order the server assigns their ids.
fn read_object(
    buf: &[u8],
    off: &mut usize,
    desc: &TypeDescriptor,
    encoding: ServerEncoding,
    refs: &mut Vec<DmValue>,
) -> Option<DmValue> {
    let exists = rd_u8(buf, off)?;
    if exists == 1 {
        // Reference to an object decoded earlier in the same payload.
        let id = rd_i32(buf, off)?;
        return Some(refs.get(id.max(0) as usize).cloned().unwrap_or(DmValue::Null));
    }
    skip(buf, off, 4)?;
    let index = refs.len();
    refs.push(DmValue::Null);
    let value = match &desc.kind {
        TypeKind::Collection { element, .. } => {
            let _collection_type = rd_u16(buf, off)?;
            skip(buf, off, 2)?; // element type hint (go-dm bytesToNestTab skips a USINT)
            let count = rd_i32(buf, off)?;
            let mut items = Vec::new();
            for _ in 0..count.max(0) {
                items.push(read_value(buf, off, element, encoding, refs)?);
            }
            DmValue::Array { type_name: desc.name.clone(), items }
        }
        TypeKind::Struct { fields, .. } => {
            let mut values = Vec::new();
            for field in fields {
                values.push(read_value(buf, off, field, encoding, refs)?);
            }
            DmValue::Struct { type_name: desc.name.clone(), fields: values }
        }
        TypeKind::Array { .. } | TypeKind::Scalar { .. } => return None,
    };
    refs[index] = value.clone();
    Some(value)
}

/// Decode one element / field value (go-dm bytesToTypeData).
fn read_value(
    buf: &[u8],
    off: &mut usize,
    desc: &TypeDescriptor,
    encoding: ServerEncoding,
    refs: &mut Vec<DmValue>,
) -> Option<DmValue> {
    skip(buf, off, 1)?;
    let flag = rd_u8(buf, off)?;
    let TypeKind::Scalar { type_code, .. } = &desc.kind else {
        return if flag & 1 == 0 {
            Some(DmValue::Null)
        } else {
            read_composite(buf, off, desc, encoding, refs)
        };
    };
    match *type_code {
        // BOOLEAN: the flag byte is the value (0 = false, not NULL).
        BOOLEAN => Some(DmValue::Boolean(flag != 0)),
        BLOB | CLOB => {
            if flag & 1 == 0 {
                return Some(DmValue::Null);
            }
            let len = rd_i32(buf, off)?;
            let end = *off + len.max(0) as usize;
            let data = buf.get(*off..end)?;
            *off = end;
            Some(if *type_code == CLOB {
                DmValue::Text(decode_from_server(encoding, data))
            } else {
                DmValue::Bytea(data.to_vec())
            })
        }
        _ => {
            if flag & 1 == 0 {
                return Some(DmValue::Null);
            }
            let mut len = rd_u16(buf, off)?;
            if len == 0xFFFE {
                return Some(DmValue::Null);
            }
            if len == 0xFFFF {
                len = rd_i32(buf, off)? as u16;
            }
            let end = *off + len as usize;
            let data = buf.get(*off..end)?;
            *off = end;
            decode_scalar(data, desc, encoding)
        }
    }
}

/// Decode a nested composite value (go-dm bytesToArray / bytesToSArray /
/// bytesToRecord / bytesToObj).
fn read_composite(
    buf: &[u8],
    off: &mut usize,
    desc: &TypeDescriptor,
    encoding: ServerEncoding,
    refs: &mut Vec<DmValue>,
) -> Option<DmValue> {
    match &desc.kind {
        TypeKind::Collection { .. } => read_object(buf, off, desc, encoding, refs),
        TypeKind::Struct { type_code, fields } => {
            if *type_code == PLTYPE_RECORD {
                skip(buf, off, 4)?; // buf len
                let mut values = Vec::new();
                for field in fields {
                    values.push(read_value(buf, off, field, encoding, refs)?);
                }
                Some(DmValue::Struct { type_name: desc.name.clone(), fields: values })
            } else {
                read_object(buf, off, desc, encoding, refs)
            }
        }
        TypeKind::Array { type_code, element, .. } => {
            let mut items = Vec::new();
            if *type_code == SARRAY {
                skip(buf, off, 4)?; // buf len
                let count = rd_i32(buf, off)?;
                for _ in 0..count.max(0) {
                    items.push(read_value(buf, off, element, encoding, refs)?);
                }
            } else {
                skip(buf, off, 4)?; // buf len
                let count = rd_i32(buf, off)?;
                skip(buf, off, 8)?; // item size, object count
                let string_count = rd_i32(buf, off)?;
                skip(buf, off, 4 * string_count.max(0) as usize)?;
                for _ in 0..count.max(0) {
                    items.push(read_value(buf, off, element, encoding, refs)?);
                }
            }
            Some(DmValue::Array { type_name: desc.name.clone(), items })
        }
        TypeKind::Scalar { .. } => None,
    }
}

/// Decode an element's bytes with the element's declared type.
fn decode_scalar(data: &[u8], desc: &TypeDescriptor, encoding: ServerEncoding) -> Option<DmValue> {
    let TypeKind::Scalar { type_code, .. } = desc.kind else {
        return None;
    };
    if data.is_empty() {
        return Some(DmValue::Null);
    }
    match crate::DmValueType::from_type_code(type_code) {
        Some(ty) => crate::decode_value(ty, data, None),
        None => Some(DmValue::Text(decode_from_server(encoding, data))),
    }
}

/// Wire bytes of a scalar element / field for its declared type code (go-dm
/// toMemberObj → G2DB.fromObject): values are converted to the declared
/// type. `None` when the value cannot be represented.
fn scalar_bytes(
    value: &DmValue,
    type_code: i32,
    db_timezone: i16,
    encoding: ServerEncoding,
) -> Option<Vec<u8>> {
    match type_code {
        TINYINT => Some(vec![i64_of(value)? as u8]),
        SMALLINT => Some((i64_of(value)? as i16).to_le_bytes().to_vec()),
        INT | XDEC_INT32 => Some((i64_of(value)? as i32).to_le_bytes().to_vec()),
        BIGINT | XDEC_INT64 => Some(i64_of(value)?.to_le_bytes().to_vec()),
        REAL => Some((f64_of(value)? as f32).to_le_bytes().to_vec()),
        DOUBLE => Some(f64_of(value)?.to_le_bytes().to_vec()),
        BIT => Some(vec![u8::from(bool_of(value)?)]),
        CHAR | VARCHAR2 | VARCHAR => {
            if matches!(value, DmValue::LobLocator(_)) {
                return None;
            }
            Some(encode_to_server(encoding, &item_text(value)))
        }
        BINARY | VARBINARY | BLOB => match value {
            DmValue::Bytea(b) => Some(b.clone()),
            DmValue::Text(s) => Some(encode_to_server(encoding, s)),
            _ => None,
        },
        CLOB => Some(encode_to_server(encoding, &item_text(value))),
        DECIMAL => match value {
            DmValue::Decimal(d) => encode_dm_decimal(d),
            DmValue::Text(s) => encode_dm_decimal(&s.trim().parse().ok()?),
            _ => None,
        },
        DATE | TIME | DATETIME | DATETIME2 | TIME_TZ | DATETIME_TZ | DATETIME2_TZ => {
            pack_datetime(value, type_code, db_timezone)
        }
        INTERVAL_YM | INTERVAL_DT => {
            let ty = crate::DmValueType::from_type_code(type_code)?;
            match value {
                DmValue::Text(_) => Some(crate::encode_value(ty, value)),
                DmValue::IntervalYm(_) | DmValue::IntervalDs(_) => {
                    Some(crate::encode_value(ty, &DmValue::Text(item_text(value))))
                }
                _ => None,
            }
        }
        _ => None,
    }
}

fn i64_of(value: &DmValue) -> Option<i64> {
    match value {
        DmValue::TinyInt(v) => Some(i64::from(*v)),
        DmValue::SmallInt(v) => Some(i64::from(*v)),
        DmValue::Int(v) => Some(i64::from(*v)),
        DmValue::BigInt(v) => Some(*v),
        DmValue::Boolean(v) => Some(i64::from(*v)),
        DmValue::Float(v) => Some(*v as i64),
        DmValue::Double(v) => Some(*v as i64),
        DmValue::Decimal(v) => v.trunc().to_string().parse().ok(),
        DmValue::Text(v) => v.trim().parse().ok(),
        _ => None,
    }
}

fn f64_of(value: &DmValue) -> Option<f64> {
    match value {
        DmValue::Float(v) => Some(f64::from(*v)),
        DmValue::Double(v) => Some(*v),
        DmValue::Decimal(v) => Some(v.to_string().parse().ok()?),
        _ => i64_of(value).map(|v| v as f64),
    }
}

fn bool_of(value: &DmValue) -> Option<bool> {
    match value {
        DmValue::Boolean(v) => Some(*v),
        DmValue::Text(v) => match v.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "t" | "y" | "yes" => Some(true),
            "0" | "false" | "f" | "n" | "no" => Some(false),
            _ => None,
        },
        DmValue::LobLocator(_) | DmValue::Null => None,
        other => i64_of(other).map(|v| v != 0),
    }
}

/// DM binary DECIMAL (go-dm o.go newDecimal + encodeDecimal).
fn encode_dm_decimal(d: &rust_decimal::Decimal) -> Option<Vec<u8>> {
    const FLAG_ZERO: u8 = 0x80;
    const FLAG_POSITIVE: i32 = 0xC1;
    const FLAG_NEGTIVE: i32 = 0x3E;
    const POSITIVE_EXP_MAX: i32 = 0xFF - 0xC1;
    const EXP_MAX: i32 = 0xFF - 1 - 0xC1;
    const EXP_MIN: i32 = 0x3E + 1 - 0x7F;
    const NUM_POSITIVE: i32 = 1;
    const NUM_NEGTIVE: i32 = 101;
    const XDEC_SIZE: usize = 21;
    if d.is_zero() {
        return Some(vec![FLAG_ZERO]);
    }
    let sign = if d.is_sign_negative() { -1 } else { 1 };
    let mut digits = d.normalize().to_string();
    if sign < 0 {
        digits.remove(0);
    }
    let mut weight = 0i32;
    if let Some(point) = digits.find('.') {
        if digits.starts_with("0.") {
            // 0.00ddd: the leading zeros after the point move into the weight
            let zeros = 2 + digits[2..].bytes().take_while(|&b| b == b'0').count();
            weight -= (zeros - 2) as i32 + (digits.len() - zeros) as i32;
            digits = digits[zeros..].to_string();
        } else {
            weight -= (digits.len() - point - 1) as i32;
            digits.remove(point);
        }
    }
    // trailing zeros carry no information
    let last = digits.len() - 1;
    let mut i = last;
    while i > 0 && digits.as_bytes()[i] == b'0' {
        i -= 1;
    }
    digits.truncate(i + 1);
    weight += (last - i) as i32;
    // digits are packed two per byte
    if weight % 2 != 0 {
        digits.push('0');
        weight -= 1;
    }
    if digits.len() % 2 != 0 {
        digits.insert(0, '0');
    }
    let bytes = digits.as_bytes();
    let exp = (weight + bytes.len() as i32) / 2 - 1;
    let real_exp_max = if sign > 0 { POSITIVE_EXP_MAX } else { EXP_MAX };
    if exp > real_exp_max || exp < EXP_MIN {
        return None;
    }
    let mut valid_len = bytes.len() / 2 + 1;
    if sign < 0 && valid_len >= XDEC_SIZE {
        valid_len = XDEC_SIZE - 1;
    } else if valid_len > XDEC_SIZE {
        valid_len = XDEC_SIZE;
    }
    let ret_len = if sign < 0 { valid_len + 1 } else { valid_len };
    let mut out = vec![0u8; ret_len];
    out[0] = if sign > 0 { (exp + FLAG_POSITIVE) as u8 } else { (FLAG_NEGTIVE - exp) as u8 };
    let mut ibytes = 1;
    let mut ichar = 0;
    while ibytes < valid_len {
        let digit = i32::from((bytes[ichar] - b'0') * 10 + (bytes[ichar + 1] - b'0'));
        ichar += 2;
        out[ibytes] = if sign > 0 { (digit + NUM_POSITIVE) as u8 } else { (NUM_NEGTIVE - digit) as u8 };
        ibytes += 1;
    }
    if sign < 0 && ibytes < ret_len {
        out[ibytes] = 0x66;
        ibytes += 1;
    }
    if ibytes < ret_len {
        out[ibytes] = 0;
    }
    Some(out)
}

/// Packed temporal cell (go-dm h.go encode): DATE 3 bytes, TIME 5, DATETIME
/// 8, DATETIME2 9, *_TZ + 2 bytes holding the database timezone in minutes.
fn pack_datetime(value: &DmValue, type_code: i32, db_timezone: i16) -> Option<Vec<u8>> {
    use chrono::{Datelike, Timelike};
    let (mut year, mut month, mut day, mut hour, mut minute, mut second, mut nano): (i32, u32, u32, u32, u32, u32, u32) =
        match value {
            DmValue::Date(d) => (d.year(), d.month(), d.day(), 0, 0, 0, 0),
            DmValue::Time(t) => (1970, 1, 1, t.hour(), t.minute(), t.second(), t.nanosecond()),
            DmValue::Timestamp(ts) => {
                (ts.year(), ts.month(), ts.day(), ts.hour(), ts.minute(), ts.second(), ts.nanosecond())
            }
            DmValue::Text(s) => {
                let s = s.trim();
                if let Ok(d) = chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d") {
                    (d.year(), d.month(), d.day(), 0, 0, 0, 0)
                } else if let Some(t) = ["%H:%M:%S%.f", "%H:%M:%S", "%H%M%S"].iter().find_map(|f| chrono::NaiveTime::parse_from_str(s, f).ok()) {
                    (1970, 1, 1, t.hour(), t.minute(), t.second(), t.nanosecond())
                } else if let Some(ts) = ["%Y-%m-%d %H:%M:%S%.f", "%Y-%m-%d %H:%M:%S", "%Y-%m-%dT%H:%M:%S%.f"]
                    .iter()
                    .find_map(|f| chrono::NaiveDateTime::parse_from_str(s, f).ok())
                {
                    (ts.year(), ts.month(), ts.day(), ts.hour(), ts.minute(), ts.second(), ts.nanosecond())
                } else {
                    return None;
                }
            }
            _ => return None,
        };
    // A DATE carries no time, a TIME no date (go-dm toDTFromTime).
    if type_code == DATE {
        hour = 0;
        minute = 0;
        second = 0;
        nano = 0;
    }
    if type_code == TIME || type_code == TIME_TZ {
        year = 1970;
        month = 1;
        day = 1;
    }
    let (month, day, hour, minute, second) = (month as i32, day as i32, hour as i32, minute as i32, second as i32);
    let mut out = Vec::with_capacity(11);
    let needs_date = matches!(type_code, DATE | DATETIME | DATETIME_TZ | DATETIME2 | DATETIME2_TZ);
    if needs_date {
        out.push((year & 0xFF) as u8);
        out.push(if year >= 0 {
            ((year >> 8) | ((month & 1) << 7)) as u8
        } else {
            ((year >> 8) & (((month & 1) << 7) | 0x7F)) as u8
        });
        out.push((((month & 0x0E) >> 1) | (day << 3)) as u8);
    }
    // DATETIME keeps microseconds, DATETIME2 nanoseconds.
    let frac: i32 = if matches!(type_code, TIME | TIME_TZ | DATETIME | DATETIME_TZ) { (nano / 1000) as i32 } else { nano as i32 };
    if type_code != DATE {
        out.push((hour | ((minute & 0x07) << 5)) as u8);
        out.push((((minute & 0x38) >> 3) | ((second & 0x1F) << 3)) as u8);
        out.push((((second & 0x20) >> 5) | ((frac & 0x7F) << 1)) as u8);
        out.push(((frac >> 7) & 0xFF) as u8);
        out.push(((frac >> 15) & 0xFF) as u8);
        if matches!(type_code, DATETIME2 | DATETIME2_TZ) {
            out.push(((frac >> 23) & 0xFF) as u8);
        }
    }
    match type_code {
        // go-dm writes the timezone over the third fraction byte of DATETIME2_TZ
        DATETIME2_TZ => out[8..10].copy_from_slice(&db_timezone.to_le_bytes()),
        TIME_TZ | DATETIME_TZ => out.extend_from_slice(&db_timezone.to_le_bytes()),
        _ => {}
    }
    Some(out)
}

/// `[u16 len][bytes]` name.
fn put_name(out: &mut Vec<u8>, name: &str, encoding: ServerEncoding) {
    let bytes = encode_to_server(encoding, name);
    put_u16(out, bytes.len() as u16);
    out.extend(bytes);
}

fn put_u16(out: &mut Vec<u8>, v: u16) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn put_i32(out: &mut Vec<u8>, v: i32) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn rd_u8(b: &[u8], off: &mut usize) -> Option<u8> {
    let v = *b.get(*off)?;
    *off += 1;
    Some(v)
}

fn rd_u16(b: &[u8], off: &mut usize) -> Option<u16> {
    let bytes = b.get(*off..*off + 2)?;
    *off += 2;
    Some(u16::from_le_bytes([bytes[0], bytes[1]]))
}

fn rd_i32(b: &[u8], off: &mut usize) -> Option<i32> {
    let bytes = b.get(*off..*off + 4)?;
    *off += 4;
    Some(i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

fn skip(b: &[u8], off: &mut usize, n: usize) -> Option<()> {
    let end = *off + n;
    if end > b.len() {
        return None;
    }
    *off = end;
    Some(())
}

/// `[i16 length][bytes]` string.
fn rd_str(b: &[u8], off: &mut usize, encoding: ServerEncoding) -> Option<String> {
    let len = rd_u16(b, off)? as usize;
    let bytes = b.get(*off..*off + len)?;
    *off += len;
    Some(decode_from_server(encoding, bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal::Decimal;

    /// Descriptor of `DM_RT_INT_ARR AS VARRAY(10) OF INT` as captured on
    /// DM 8.1.2.128 (CLASS collection): type, name, sch id, pack id, object
    /// id 4, object version, outer id, outer version, sub id, collection
    /// type VARRAY, max count, then the INT element descriptor.
    fn int_varray_desc() -> Vec<u8> {
        let mut d = Vec::new();
        d.extend_from_slice(&CLASS.to_le_bytes());
        d.extend_from_slice(&(13i16).to_le_bytes());
        d.extend_from_slice(b"DM_RT_INT_ARR");
        d.extend_from_slice(&[0; 8]); // sch id, pack id
        d.extend_from_slice(&4i32.to_le_bytes()); // object id 4 = collection
        d.extend_from_slice(&[0; 4 + 8]); // object version, outer id + outer version
        d.extend_from_slice(&0u16.to_le_bytes()); // sub id
        d.extend_from_slice(&collection::VARRAY.to_le_bytes());
        d.extend_from_slice(&10i32.to_le_bytes());
        d.extend_from_slice(&7i32.to_le_bytes());
        d.extend_from_slice(&4i32.to_le_bytes());
        d.extend_from_slice(&0i32.to_le_bytes());
        d
    }

    fn person_desc() -> TypeDescriptor {
        let mut desc = Vec::new();
        desc.extend_from_slice(&CLASS.to_le_bytes());
        desc.extend_from_slice(&(12i16).to_le_bytes());
        desc.extend_from_slice(b"DM_RT_PERSON");
        desc.extend_from_slice(&[0; 8]); // sch id, pack id
        desc.extend_from_slice(&1i32.to_le_bytes()); // object id (not a collection)
        desc.extend_from_slice(&[0; 4]); // object version
        desc.extend_from_slice(&2u16.to_le_bytes());
        desc.extend_from_slice(&2i32.to_le_bytes()); // VARCHAR
        desc.extend_from_slice(&80i32.to_le_bytes());
        desc.extend_from_slice(&0i32.to_le_bytes());
        desc.extend_from_slice(&7i32.to_le_bytes()); // INT
        desc.extend_from_slice(&4i32.to_le_bytes());
        desc.extend_from_slice(&0i32.to_le_bytes());
        let mut cur = 0;
        TypeDescriptor::unpack(&desc, &mut cur, ServerEncoding::Utf8).unwrap()
    }

    /// `DM_RT_NT AS TABLE OF VARCHAR(30)` (nested table) as the server
    /// reports it for the column DM_RT_T_NT.V and for a parameter of that type.
    fn nested_table_desc() -> TypeDescriptor {
        let mut desc = Vec::new();
        desc.extend_from_slice(&CLASS.to_le_bytes());
        desc.extend_from_slice(&(8i16).to_le_bytes());
        desc.extend_from_slice(b"DM_RT_NT");
        desc.extend_from_slice(&[0; 8]);
        desc.extend_from_slice(&4i32.to_le_bytes());
        desc.extend_from_slice(&[0; 4 + 8]);
        desc.extend_from_slice(&0u16.to_le_bytes());
        desc.extend_from_slice(&collection::NESTED_TABLE.to_le_bytes());
        desc.extend_from_slice(&i32::MAX.to_le_bytes());
        desc.extend_from_slice(&2i32.to_le_bytes()); // VARCHAR(120 bytes)
        desc.extend_from_slice(&120i32.to_le_bytes());
        desc.extend_from_slice(&0i32.to_le_bytes());
        let mut cur = 0;
        TypeDescriptor::unpack(&desc, &mut cur, ServerEncoding::Utf8).unwrap()
    }

    /// `DM_RT_REC AS RECORD (A INT, B VARCHAR(10))` as reported for a
    /// PLTYPE_RECORD procedure parameter.
    fn record_desc() -> TypeDescriptor {
        let mut desc = Vec::new();
        desc.extend_from_slice(&PLTYPE_RECORD.to_le_bytes());
        desc.extend_from_slice(&(9i16).to_le_bytes());
        desc.extend_from_slice(b"DM_RT_REC");
        desc.extend_from_slice(&[0; 16]);
        desc.extend_from_slice(&2u16.to_le_bytes());
        desc.extend_from_slice(&7i32.to_le_bytes());
        desc.extend_from_slice(&4i32.to_le_bytes());
        desc.extend_from_slice(&0i32.to_le_bytes());
        desc.extend_from_slice(&2i32.to_le_bytes());
        desc.extend_from_slice(&40i32.to_le_bytes());
        desc.extend_from_slice(&0i32.to_le_bytes());
        let mut cur = 0;
        TypeDescriptor::unpack(&desc, &mut cur, ServerEncoding::Utf8).unwrap()
    }

    fn object_payload(body: &[u8]) -> Vec<u8> {
        let mut p = vec![0u8; 8]; // magic + embedded descriptor length 0
        p.extend_from_slice(body);
        p
    }

    fn int_item(v: i32) -> Vec<u8> {
        let mut b = vec![0, 1, 4, 0];
        b.extend_from_slice(&v.to_le_bytes());
        b
    }

    fn bytes(hex: &str) -> Vec<u8> {
        let hex: String = hex.chars().filter(|c| c.is_ascii_hexdigit()).collect();
        hex.as_bytes().chunks(2).map(|c| u8::from_str_radix(std::str::from_utf8(c).unwrap(), 16).unwrap()).collect()
    }

    fn varray_value() -> DmValue {
        DmValue::array("DM_RT_INT_ARR", [DmValue::Int(1), DmValue::Int(2), DmValue::Int(3)])
    }

    #[test]
    fn unpacks_collection_descriptor() {
        let mut cur = 0;
        let d = TypeDescriptor::unpack(&int_varray_desc(), &mut cur, ServerEncoding::Utf8).unwrap();
        assert_eq!(cur, int_varray_desc().len());
        assert_eq!(d.name, "DM_RT_INT_ARR");
        assert_eq!(d.dtype(), CLASS);
        match &d.kind {
            TypeKind::Collection { collection_type, max_count, element } => {
                assert_eq!(*collection_type, collection::VARRAY);
                assert_eq!(*max_count, 10);
                assert_eq!(element.scalar_type_code(), Some(7));
            }
            other => panic!("{other:?}"),
        }
    }

    /// Captured payload of `DM_RT_INT_ARR(1,2,3)`.
    #[test]
    fn decodes_varray_of_int() {
        let mut cur = 0;
        let d = TypeDescriptor::unpack(&int_varray_desc(), &mut cur, ServerEncoding::Utf8).unwrap();
        let mut body = vec![0]; // exist flag
        body.extend_from_slice(&[0; 4]); // total length (the decoder ignores it)
        body.extend_from_slice(&collection::VARRAY.to_le_bytes());
        body.extend_from_slice(&7u16.to_le_bytes()); // element type hint: INT
        body.extend_from_slice(&3i32.to_le_bytes());
        for v in [1i32, 2, 3] {
            body.extend(int_item(v));
        }
        let v = decode_object_blob(&object_payload(&body), &d, ServerEncoding::Utf8).unwrap();
        assert_eq!(complex_text(&v).unwrap(), "DM_RT_INT_ARR(1,2,3)");
        // go-dm ctlnToBytes writes the total length (37) after the exist flag
        body[1..5].copy_from_slice(&37i32.to_le_bytes());
        assert_eq!(encode_object(&v, &d, 480, ServerEncoding::Utf8, d.dtype()).unwrap(), body);
        assert_eq!(encode_object(&varray_value(), &d, 480, ServerEncoding::Utf8, d.dtype()).unwrap(), body);
    }

    /// Captured payload of `DM_RT_PERSON('alice', 30)` — VARCHAR + INT fields.
    #[test]
    fn decodes_record_and_null_field() {
        let d = person_desc();
        let mut body = vec![0];
        body.extend_from_slice(&[0; 4]);
        body.extend_from_slice(&[0, 1, 5, 0]);
        body.extend_from_slice(b"alice");
        body.extend_from_slice(&[0, 0]); // second field NULL
        let v = decode_object_blob(&object_payload(&body), &d, ServerEncoding::Utf8).unwrap();
        assert_eq!(complex_text(&v).unwrap(), "DM_RT_PERSON(alice,NULL)");
        match &v {
            DmValue::Struct { fields, .. } => {
                assert!(matches!(&fields[0], DmValue::Text(s) if s == "alice"));
                assert!(matches!(&fields[1], DmValue::Null));
            }
            other => panic!("{other:?}"),
        }
        // go-dm structToBytes: flag, i32 total length, then the field values
        let mut expected = vec![0];
        expected.extend_from_slice(&16i32.to_le_bytes());
        expected.extend_from_slice(&body[5..]);
        assert_eq!(encode_object(&v, &d, 480, ServerEncoding::Utf8, d.dtype()).unwrap(), expected);
        assert!(encode_object(&varray_value(), &d, 480, ServerEncoding::Utf8, d.dtype()).is_none(), "array for a struct descriptor");
    }

    #[test]
    fn truncated_payload_is_rejected() {
        let mut cur = 0;
        let d = TypeDescriptor::unpack(&int_varray_desc(), &mut cur, ServerEncoding::Utf8).unwrap();
        assert!(decode_object_blob(&[0u8; 7], &d, ServerEncoding::Utf8).is_none());
        let mut body = vec![0];
        body.extend_from_slice(&[0; 4]);
        body.extend_from_slice(&collection::VARRAY.to_le_bytes());
        body.extend_from_slice(&7u16.to_le_bytes());
        body.extend_from_slice(&2i32.to_le_bytes());
        body.extend(int_item(1)); // second item missing
        assert!(decode_object_blob(&object_payload(&body), &d, ServerEncoding::Utf8).is_none());
    }

    #[test]
    fn complex_type_detection_matches_go_dm() {
        assert!(is_complex_type(12, 5));
        assert!(!is_complex_type(12, 0));
        assert!(is_complex_type(ARRAY, 0));
        assert!(is_complex_type(CLASS, 0));
        assert!(!is_complex_type(19, 0));
    }

    /// In-row cell of `DM_RT_NT('a','b')` captured on DM 8.1.2.128: the
    /// embedded descriptor and the object bytes must both be reproduced.
    #[test]
    fn nested_table_matches_captured_server_bytes() {
        let d = nested_table_desc();
        assert_eq!(d.check_descriptor(), bytes("77 00 01 02 00 FF FF FF 7F 02 00 78 00 00 00"));
        let captured = bytes("00 17 00 00 00 02 00 02 00 02 00 00 00 00 01 01 00 61 00 01 01 00 62");
        let v = decode_object_blob(&object_payload(&captured), &d, ServerEncoding::Utf8).unwrap();
        assert_eq!(complex_text(&v).unwrap(), "DM_RT_NT(a,b)");
        assert_eq!(encode_object(&v, &d, 480, ServerEncoding::Utf8, d.dtype()).unwrap(), captured);

        let empty = decode_object_blob(&object_payload(&bytes("00 0D 00 00 00 02 00 02 00 00 00 00 00")), &d, ServerEncoding::Utf8).unwrap();
        assert_eq!(complex_text(&empty).unwrap(), "DM_RT_NT()");

        // the BLOB form a composite column is bound with: magic + descriptor + object
        let mut expected = Vec::new();
        expected.extend_from_slice(&OBJECT_BLOB_MAGIC.to_le_bytes());
        expected.extend_from_slice(&15i32.to_le_bytes());
        expected.extend_from_slice(&bytes("77 00 01 02 00 FF FF FF 7F 02 00 78 00 00 00"));
        expected.extend_from_slice(&captured);
        assert_eq!(encode_object_blob(&v, &d, 480, ServerEncoding::Utf8).unwrap(), expected);
    }

    /// A VARRAY of objects: nested values carry their own object layout.
    #[test]
    fn encodes_collection_of_objects() {
        let mut desc = Vec::new();
        desc.extend_from_slice(&CLASS.to_le_bytes());
        desc.extend_from_slice(&(16i16).to_le_bytes());
        desc.extend_from_slice(b"DM_RT_PERSON_ARR");
        desc.extend_from_slice(&[0; 8]); // sch id, pack id
        desc.extend_from_slice(&4i32.to_le_bytes());
        desc.extend_from_slice(&[0; 4 + 8]); // object version, outer id + version
        desc.extend_from_slice(&0u16.to_le_bytes()); // sub id
        desc.extend_from_slice(&collection::VARRAY.to_le_bytes());
        desc.extend_from_slice(&5i32.to_le_bytes());
        let mut cur = 0;
        // wire bytes of the person descriptor
        let mut pd = Vec::new();
        pd.extend_from_slice(&CLASS.to_le_bytes());
        pd.extend_from_slice(&(12i16).to_le_bytes());
        pd.extend_from_slice(b"DM_RT_PERSON");
        pd.extend_from_slice(&[0; 8]);
        pd.extend_from_slice(&1i32.to_le_bytes());
        pd.extend_from_slice(&[0; 4]);
        pd.extend_from_slice(&2u16.to_le_bytes());
        pd.extend_from_slice(&2i32.to_le_bytes());
        pd.extend_from_slice(&80i32.to_le_bytes());
        pd.extend_from_slice(&0i32.to_le_bytes());
        pd.extend_from_slice(&7i32.to_le_bytes());
        pd.extend_from_slice(&4i32.to_le_bytes());
        pd.extend_from_slice(&0i32.to_le_bytes());
        desc.extend_from_slice(&pd);
        let d = TypeDescriptor::unpack(&desc, &mut cur, ServerEncoding::Utf8).unwrap();
        assert_eq!(cur, desc.len());
        let v = DmValue::array(
            "DM_RT_PERSON_ARR",
            [
                DmValue::structure("DM_RT_PERSON", [DmValue::Text("bob".into()), DmValue::Int(1)]),
                DmValue::structure("DM_RT_PERSON", [DmValue::Null, DmValue::Int(2)]),
            ],
        );
        let encoded = encode_object(&v, &d, 480, ServerEncoding::Utf8, d.dtype()).unwrap();
        let decoded = decode_object_blob(&object_payload(&encoded), &d, ServerEncoding::Utf8).unwrap();
        assert_eq!(decoded, v);
        // one too many elements for VARRAY(5) is rejected only past the limit
        let six = DmValue::array("DM_RT_PERSON_ARR", vec![DmValue::Null; 6]);
        assert!(encode_object(&six, &d, 480, ServerEncoding::Utf8, d.dtype()).is_none());
    }

    /// A RECORD procedure parameter is bound as `[i32 total][field…]` with
    /// no exist flag (go-dm recordToBytes); the CLASS form has one.
    #[test]
    fn record_and_object_parameter_layouts() {
        let rec = record_desc();
        let v = DmValue::structure("DM_RT_REC", [DmValue::Int(1), DmValue::Text("x".into())]);
        assert_eq!(encode_object(&v, &rec, 480, ServerEncoding::Utf8, rec.dtype()).unwrap(), bytes("11 00 00 00 00 01 04 00 01 00 00 00 00 01 01 00 78"));
        assert_eq!(rec.check_descriptor(), bytes("79 00 02 00 07 00 04 00 00 00 02 00 28 00 00 00"));

        let person = person_desc();
        let p = DmValue::structure("DM_RT_PERSON", [DmValue::Text("alice".into()), DmValue::Int(30)]);
        assert_eq!(encode_object(&p, &person, 480, ServerEncoding::Utf8, person.dtype()).unwrap(), bytes("00 16 00 00 00 00 01 05 00 61 6C 69 63 65 00 01 04 00 1E 00 00 00"));
        assert_eq!(person.check_descriptor(), bytes("77 00 00 02 00 02 00 50 00 00 00 07 00 04 00 00 00"));

        // field count must match the record
        let short = DmValue::structure("DM_RT_REC", [DmValue::Int(1)]);
        assert!(encode_object(&short, &rec, 480, ServerEncoding::Utf8, rec.dtype()).is_none());
    }

    /// Elements are converted to the declared type (go-dm G2DB.fromObject).
    #[test]
    fn elements_are_converted_to_the_declared_type() {
        let d = nested_table_desc();
        let v = DmValue::array("DM_RT_NT", [DmValue::Int(7), DmValue::Boolean(true), DmValue::Decimal("2.50".parse().unwrap())]);
        assert_eq!(
            encode_object(&v, &d, 480, ServerEncoding::Utf8, d.dtype()).unwrap(),
            bytes("00 22 00 00 00 02 00 02 00 03 00 00 00 00 01 01 00 37 00 01 04 00 74 72 75 65 00 01 04 00 32 2E 35 30")
        );
    }

    #[test]
    fn dm_binary_decimal_round_trips() {
        for text in ["0", "1", "-1", "123.456", "-0.005", "1234567890.123456789", "100", "-1000000", "0.00000125"] {
            let d: Decimal = text.parse().unwrap();
            let encoded = encode_dm_decimal(&d).unwrap();
            let back = crate::decode_value(crate::DmValueType::DECIMAL, &encoded, None).unwrap();
            assert!(matches!(back, DmValue::Decimal(x) if x == d), "{text}: {encoded:02X?} -> {back:?}");
        }
        assert_eq!(encode_dm_decimal(&Decimal::ZERO).unwrap(), vec![0x80]);
    }

    #[test]
    fn packed_datetime_round_trips() {
        let ts = DmValue::Timestamp(chrono::NaiveDate::from_ymd_opt(2024, 5, 6).unwrap().and_hms_micro_opt(7, 8, 9, 123_456).unwrap());
        let packed = scalar_bytes(&ts, DATETIME, 480, ServerEncoding::Utf8).unwrap();
        assert_eq!(packed.len(), 8);
        let back = crate::decode_value(crate::DmValueType::DATETIME, &packed, None).unwrap();
        assert_eq!(back, ts);
        let date = DmValue::Date(chrono::NaiveDate::from_ymd_opt(2024, 5, 6).unwrap());
        assert_eq!(scalar_bytes(&date, DATE, 480, ServerEncoding::Utf8).unwrap().len(), 3);
        let time = DmValue::Time(chrono::NaiveTime::from_hms_micro_opt(7, 8, 9, 123_456).unwrap());
        let packed = scalar_bytes(&time, TIME, 480, ServerEncoding::Utf8).unwrap();
        assert_eq!(packed.len(), 5);
        assert_eq!(crate::decode_value(crate::DmValueType::TIME, &packed, None).unwrap(), time);
        let text = DmValue::Text("2024-05-06 07:08:09".into());
        assert_eq!(scalar_bytes(&text, DATETIME, 480, ServerEncoding::Utf8).unwrap().len(), 8);
    }
}
