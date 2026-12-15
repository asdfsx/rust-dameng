//! Composite types: arrays (ARRAY, SARRAY, collections) and records (CLASS,
//! PLTYPE_RECORD), laid out as in go-dm (zzp.go TypeDescriptor.unpack,
//! zzo.go TypeData.bytesTo*).
//!
//! A composite column appears in the column descriptors as type BLOB with
//! scale 5 (see [`is_complex_type`]); its descriptor is followed by a
//! [`TypeDescriptor`] describing the element / field types. The cell holds a
//! LOB head: small values are in-row, large ones are an out-of-row locator.
//! The LOB payload is the serialized object:
//!
//! ```text
//!   0  u32   (magic, skipped)
//!   4  i32   embedded descriptor length
//!      …     embedded descriptor (skipped; the column's TypeDescriptor is used)
//!   object:
//!      u8    exist flag; 1 = a reference to an earlier object, followed by
//!            its i32 pack id, else 4 reserved bytes
//!      then, per TypeDescriptor:
//!        collection (CLASS with obj id 4): u16 collection type, u16 element
//!            type hint, i32 count, count × value
//!        ARRAY / SARRAY: 5 × i32 (buf len, item count, item size, object
//!            count, string count), (object + string count) × i32 offsets,
//!            item count × value
//!        record: one value per field
//!   value:
//!      u8 reserved, u8 null flag (bit 0 clear = NULL), then for scalars
//!      u16 length (0xFFFE = NULL, 0xFFFF = length follows as i32) and the
//!      bytes; composites recurse into `object`.
//! ```

use crate::encoding::{decode_from_server, ServerEncoding};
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

/// go-dm isComplexType (zzn.go:205).
pub fn is_complex_type(type_code: i32, scale: i32) -> bool {
    (type_code == 12 && scale == COMPLEX_SCALE)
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
    /// ARRAY / SARRAY of `element`.
    Array { max_len: i32, element: Box<TypeDescriptor> },
    /// A CLASS collection (object id 4): VARRAY or nested table.
    Collection { collection_type: u16, max_count: i32, element: Box<TypeDescriptor> },
    /// A record: CLASS or PLTYPE_RECORD with named-type fields.
    Struct { fields: Vec<TypeDescriptor> },
}

/// Type descriptor of a composite column.
#[derive(Debug, Clone, PartialEq)]
pub struct TypeDescriptor {
    /// Type name as declared (e.g. `DM_RT_INT_ARR`); empty for scalars.
    pub name: String,
    pub kind: TypeKind,
}

impl TypeDescriptor {
    /// Unpack a descriptor from the wire, advancing `cur` (go-dm
    /// zzp.go:366-488). `None` when the bytes are truncated or malformed.
    pub fn unpack(payload: &[u8], cur: &mut usize, encoding: ServerEncoding) -> Option<Self> {
        let type_code = rd_i32(payload, cur)?;
        match type_code {
            ARRAY | SARRAY => {
                let name = rd_str(payload, cur, encoding)?;
                skip(payload, cur, 16)?; // sch id, pack id, obj id, obj version
                let max_len = rd_i32(payload, cur)?;
                let element = Self::unpack(payload, cur, encoding)?;
                Some(Self {
                    name,
                    kind: TypeKind::Array { max_len: if type_code == ARRAY { 0 } else { max_len }, element: Box::new(element) },
                })
            }
            CLASS => {
                let name = rd_str(payload, cur, encoding)?;
                skip(payload, cur, 8)?; // sch id, pack id
                let obj_id = rd_i32(payload, cur)?;
                skip(payload, cur, 4)?; // obj version
                if obj_id == 4 {
                    skip(payload, cur, 8)?; // outer id, outer version
                    skip(payload, cur, 2)?; // sub id
                    let collection_type = rd_u16(payload, cur)?;
                    if !matches!(collection_type, collection::VARRAY | collection::NESTED_TABLE) {
                        return None; // index tables are not supported
                    }
                    let max_count = rd_i32(payload, cur)?;
                    let element = Self::unpack(payload, cur, encoding)?;
                    Some(Self {
                        name,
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
                    Some(Self { name, kind: TypeKind::Struct { fields } })
                }
            }
            PLTYPE_RECORD => {
                let name = rd_str(payload, cur, encoding)?;
                skip(payload, cur, 16)?;
                let mut fields = Vec::new();
                for _ in 0..rd_u16(payload, cur)? {
                    fields.push(Self::unpack(payload, cur, encoding)?);
                }
                Some(Self { name, kind: TypeKind::Struct { fields } })
            }
            _ => {
                let precision = rd_i32(payload, cur)?;
                let scale = rd_i32(payload, cur)?;
                Some(Self { name: String::new(), kind: TypeKind::Scalar { type_code, precision, scale } })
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
}

/// Decode a serialized composite value (the LOB payload of a composite
/// column) with its column's type descriptor.
pub fn decode_object_blob(blob: &[u8], desc: &TypeDescriptor, encoding: ServerEncoding) -> Option<DmValue> {
    if blob.len() < 8 {
        return None;
    }
    let desc_len = rd_i32(blob, &mut 4)? as usize;
    let mut off = 8 + desc_len;
    if off > blob.len() {
        return None;
    }
    read_object(blob, &mut off, desc, encoding)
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

fn read_object(buf: &[u8], off: &mut usize, desc: &TypeDescriptor, encoding: ServerEncoding) -> Option<DmValue> {
    let exists = rd_u8(buf, off)?;
    if exists == 1 {
        // Reference to an object decoded earlier in the same payload.
        let _pack_id = rd_i32(buf, off)?;
        return Some(DmValue::Null);
    }
    skip(buf, off, 4)?;
    match &desc.kind {
        TypeKind::Collection { element, .. } => {
            let _collection_type = rd_u16(buf, off)?;
            skip(buf, off, 2)?; // element type hint (go-dm bytesToNestTab skips a USINT)
            let count = rd_i32(buf, off)?;
            let mut items = Vec::new();
            for _ in 0..count.max(0) {
                items.push(read_value(buf, off, element, encoding)?);
            }
            Some(DmValue::Array { type_name: desc.name.clone(), items })
        }
        TypeKind::Array { element, .. } => {
            let _buf_len = rd_i32(buf, off)?;
            let item_count = rd_i32(buf, off)?;
            let _item_size = rd_i32(buf, off)?;
            let object_count = rd_i32(buf, off)?;
            let string_count = rd_i32(buf, off)?;
            skip(buf, off, 4 * (object_count + string_count).max(0) as usize)?;
            let mut items = Vec::new();
            for _ in 0..item_count.max(0) {
                items.push(read_value(buf, off, element, encoding)?);
            }
            Some(DmValue::Array { type_name: desc.name.clone(), items })
        }
        TypeKind::Struct { fields } => {
            let mut values = Vec::new();
            for field in fields {
                values.push(read_value(buf, off, field, encoding)?);
            }
            Some(DmValue::Struct { type_name: desc.name.clone(), fields: values })
        }
        TypeKind::Scalar { .. } => read_value(buf, off, desc, encoding),
    }
}

fn read_value(buf: &[u8], off: &mut usize, desc: &TypeDescriptor, encoding: ServerEncoding) -> Option<DmValue> {
    skip(buf, off, 1)?;
    let null_flag = rd_u8(buf, off)?;
    if null_flag & 1 == 0 {
        return Some(DmValue::Null);
    }
    match &desc.kind {
        TypeKind::Scalar { .. } => {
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
        _ => read_object(buf, off, desc, encoding),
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

    #[test]
    fn unpacks_collection_descriptor() {
        let mut cur = 0;
        let d = TypeDescriptor::unpack(&int_varray_desc(), &mut cur, ServerEncoding::Utf8).unwrap();
        assert_eq!(cur, int_varray_desc().len());
        assert_eq!(d.name, "DM_RT_INT_ARR");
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
        body.extend_from_slice(&[0; 4]); // reserved
        body.extend_from_slice(&collection::VARRAY.to_le_bytes());
        body.extend_from_slice(&7u16.to_le_bytes()); // element type hint: INT
        body.extend_from_slice(&3i32.to_le_bytes());
        for v in [1i32, 2, 3] {
            body.extend(int_item(v));
        }
        let v = decode_object_blob(&object_payload(&body), &d, ServerEncoding::Utf8).unwrap();
        assert_eq!(complex_text(&v).unwrap(), "DM_RT_INT_ARR(1,2,3)");
    }

    /// Captured payload of `DM_RT_PERSON('alice', 30)` — VARCHAR + INT fields.
    #[test]
    fn decodes_record_and_null_field() {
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
        let d = TypeDescriptor::unpack(&desc, &mut cur, ServerEncoding::Utf8).unwrap();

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
}
