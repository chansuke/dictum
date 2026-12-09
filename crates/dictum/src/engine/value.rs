//! The runtime value. Its representation is private to this crate.
//!
//! `Value` is nameable from outside only through `__private` (the derive's generated
//! `Object::field` returns one), and it has no public constructors besides what the
//! `Field` impls use. Changing the representation touches this file and the engine,
//! nothing else.

use alloc::rc::Rc;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::borrow::Borrow;
use core::cmp::Ordering;
use core::ops::ControlFlow;

use dictum_check::ir::Const;
use dictum_check::{FieldId, StructDesc};

/// A value borrowing from facts for `'a`. Cheap to clone (scalars, borrows, `Arc`s).
#[derive(Clone)]
pub struct Value<'a>(pub(crate) Repr<'a>);

/// Returned by a derived `Object::field` for an id it does not know. The evaluator
/// treats it like any other type mismatch at a field read (`Internal`, not a panic).
pub fn missing_field<'a>() -> Value<'a> {
    Value(Repr::Nil)
}

/// A derived struct, read field by field. Implemented by `#[derive(Dictum)]` only.
///
/// Contract (upheld by the derive, which generates both from one field list):
/// `field(FieldId(i))` returns a value of type `desc().fields()[i].ty()`. An
/// out-of-range id returns `missing_field()`; the evaluator reports a mismatch as an
/// internal error instead of panicking. Not `Send + Sync`: facts are borrowed by one
/// evaluation on one thread.
pub trait Object {
    /// The descriptor, for explain output and the runtime struct name.
    fn desc(&self) -> &'static StructDesc;
    /// Read one field, borrowing from `self`.
    fn field(&self, id: FieldId) -> Value<'_>;
}

/// A borrowed sequence. Elements are produced on access.
pub trait SeqView {
    /// Number of elements.
    fn len(&self) -> usize;
    /// `len() == 0`.
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
    /// Element `i`, or `None` past the end.
    fn get(&self, i: usize) -> Option<Value<'_>>;
}

/// A borrowed string-keyed map, iterated in its container's (deterministic) order.
/// Its keys are unique: the output copy relies on it.
pub trait MapView {
    /// Number of entries.
    fn len(&self) -> usize;
    /// `len() == 0`.
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
    /// Lookup.
    fn get(&self, key: &str) -> Option<Value<'_>>;
    /// Visit entries in order until `f` breaks. Internal iteration keeps the trait
    /// object-safe without boxing an iterator.
    fn for_each<'s>(&'s self, f: &mut dyn FnMut(&'s str, Value<'s>) -> ControlFlow<()>);
}

/// How deeply `reduce` may nest computed containers. Twice the syntax's depth, so
/// that a `fromJSON` value (at most [`dictum_syntax::MAX_DEPTH`]) fits inside an
/// accumulator, while every recursive walk over a value stays well within the stack.
pub(crate) const MAX_VALUE_DEPTH: u16 = 256;

/// How deep a recursive walk over a value may go. A computed value nests at most
/// [`MAX_VALUE_DEPTH`] levels, but a host's `Dynamic` can nest without bound, and
/// `string(x)` on one about 300 levels deep overflowed a debug build's 2 MiB test
/// thread. `a_host_dynamic_nested_past_the_walk_limit_is_a_depth_error` in
/// `crates/dictum/tests/api.rs` walks one at this limit, also under `just wasm`
/// with its 1 MiB stack.
pub(crate) const MAX_WALK_DEPTH: u16 = MAX_VALUE_DEPTH;

/// How deep a recursive walk over a value has gone. A function that recurses into
/// a value's elements takes one and calls [`Depth::deeper`] before each descent,
/// so a host `Dynamic` nested a million levels stops the walk instead of
/// overflowing the stack. `crates/dictum/tests/bounded_walks.rs` fails on a
/// recursive function over a value that takes no `Depth`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Depth(u16);

impl Depth {
    /// The value the walk starts from.
    pub(crate) const TOP: Depth = Depth(0);

    /// One level down, or `None` past [`MAX_WALK_DEPTH`].
    pub(crate) fn deeper(self) -> Option<Depth> {
        self.0.checked_add(1).filter(|d| *d <= MAX_WALK_DEPTH).map(Depth)
    }
}

/// The most elements a folded constant holds (as the folder's allocation budget).
const MAX_CONST_ELEMENTS: usize = 1 << 16;

/// The depth of a container of `children`.
fn nesting<'v, 'a: 'v>(children: impl Iterator<Item = &'v Value<'a>>) -> u16 {
    children.map(Value::depth).max().unwrap_or(0).saturating_add(1)
}

// Every evaluation step moves values; a time carries its zone without growing them.
#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::size_of::<Value<'static>>() == 32);

#[derive(Clone)]
pub(crate) enum Repr<'a> {
    Nil,
    Bool(bool),
    Int(i64),
    Float(f64),
    #[cfg(feature = "decimal")]
    Decimal(rust_decimal::Decimal),
    Str(Str<'a>),
    Bytes(Bytes<'a>),
    /// An instant and the zone it is shown in; comparisons use the instant only.
    Time(jiff::Timestamp, jiff::tz::TimeZone),
    Duration(jiff::SignedDuration),
    Location(jiff::tz::TimeZone),
    Array(Seq<'a>),
    Map(MapRef<'a>),
    Object(&'a dyn Object),
}

/// A string: borrowed from facts, or shared (literals, computed strings).
#[derive(Clone)]
pub(crate) enum Str<'a> {
    Borrowed(&'a str),
    Shared(Arc<str>),
}

impl Str<'_> {
    pub(crate) fn as_str(&self) -> &str {
        match self {
            Str::Borrowed(s) => s,
            Str::Shared(s) => s,
        }
    }
}

/// By text, so a `BTreeMap<Str, _>` sorts as Go does and is looked up by `&str`.
impl PartialEq for Str<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.as_str() == other.as_str()
    }
}

impl Eq for Str<'_> {}

impl PartialOrd for Str<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Str<'_> {
    fn cmp(&self, other: &Self) -> Ordering {
        self.as_str().cmp(other.as_str())
    }
}

impl Borrow<str> for Str<'_> {
    fn borrow(&self) -> &str {
        self.as_str()
    }
}

#[derive(Clone)]
pub(crate) enum Bytes<'a> {
    Borrowed(&'a [u8]),
    Shared(Arc<[u8]>),
}

impl Bytes<'_> {
    pub(crate) fn as_slice(&self) -> &[u8] {
        match self {
            Bytes::Borrowed(b) => b,
            Bytes::Shared(b) => b,
        }
    }
}

/// A sequence.
#[derive(Clone)]
pub(crate) enum Seq<'a> {
    /// A fact field; elements are read on access.
    Borrowed(&'a dyn SeqView),
    /// Built during evaluation, with its nesting depth ([`Value::depth`]).
    Owned(Arc<[Value<'a>]>, u16),
    /// A constant of the rule; elements are converted on access, so using one costs
    /// no allocation.
    Const(Arc<[Const]>),
    /// `from..to` (inclusive), never materialized; iteration is charged per element.
    Range { from: i64, to: i64 },
}

impl<'a> Seq<'a> {
    pub(crate) fn len(&self) -> usize {
        match self {
            Seq::Borrowed(v) => v.len(),
            Seq::Owned(xs, _) => xs.len(),
            Seq::Const(xs) => xs.len(),
            Seq::Range { from, to } => {
                let n = i128::from(*to).saturating_sub(i128::from(*from)).saturating_add(1).max(0);
                usize::try_from(n).unwrap_or(usize::MAX)
            }
        }
    }

    pub(crate) fn get(&self, i: usize) -> Option<Value<'a>> {
        match self {
            Seq::Borrowed(v) => v.get(i),
            Seq::Owned(xs, _) => xs.get(i).cloned(),
            Seq::Const(xs) => xs.get(i).map(Value::from_const),
            Seq::Range { from, to } => {
                let n = from.checked_add(i64::try_from(i).ok()?)?;
                (n <= *to).then_some(Value::int(n))
            }
        }
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = Value<'a>> + '_ {
        (0..self.len()).map_while(|i| self.get(i))
    }
}

/// A string-keyed map.
#[derive(Clone)]
pub(crate) enum MapRef<'a> {
    /// A fact field.
    Borrowed(&'a dyn MapView),
    /// A map built during evaluation: insertion order, unique keys (checked when
    /// built), and a way to find a key in O(log n).
    Owned(Rc<OwnedMap<'a>>, u16),
    /// A constant of the rule, as `Seq::Const`.
    Const(Arc<[(Arc<str>, Const)]>),
}

/// The entries of a map built during evaluation, and how to find a key among them.
/// It is shared by `Rc`: a `Value` may borrow a host's `MapView`, which need not be
/// `Sync`, so a value never crosses threads.
/// With a scan, a rule that looks up each key of a large map from the facts, such as
/// `all(keys(m), m[#] > 0)`, took n * n / 2 comparisons for n steps of its budget.
pub(crate) struct OwnedMap<'a> {
    kvs: Vec<(Str<'a>, Value<'a>)>,
    lookup: Lookup,
}

/// How [`OwnedMap::get`] finds a key.
enum Lookup {
    /// A few entries: a scan costs no more than a search in halves, and needs no index.
    Scan,
    /// The entries are in key order already, as `fromJSON` and `fromPairs` build them.
    Sorted,
    /// The positions of the entries in key order, for a larger map in another order,
    /// such as `groupBy`'s. It adds a word per entry, a quarter of what the entry costs.
    ByKey(Vec<usize>),
}

/// The most entries a map finds a key in by a scan, here and in `DynMap`.
pub(crate) const SCAN_MAX: usize = 16;

impl<'a> OwnedMap<'a> {
    fn new(kvs: Vec<(Str<'a>, Value<'a>)>) -> Self {
        let key = |i: usize| kvs.get(i).map(|(k, _)| k);
        let lookup = if kvs.len() <= SCAN_MAX {
            Lookup::Scan
        } else if kvs.windows(2).all(|w| matches!(w, [(a, _), (b, _)] if a < b)) {
            Lookup::Sorted
        } else {
            let mut by_key: Vec<usize> = (0..kvs.len()).collect();
            by_key.sort_unstable_by(|&i, &j| key(i).cmp(&key(j)));
            Lookup::ByKey(by_key)
        };
        OwnedMap { kvs, lookup }
    }

    fn get(&self, key: &str) -> Option<&Value<'a>> {
        let found = match &self.lookup {
            Lookup::Scan => self.kvs.iter().find(|(k, _)| k.as_str() == key),
            Lookup::Sorted => {
                let at = self.kvs.binary_search_by(|(k, _)| k.as_str().cmp(key)).ok();
                at.and_then(|i| self.kvs.get(i))
            }
            Lookup::ByKey(by_key) => {
                let key_at = |i: usize| self.kvs.get(i).map(|(k, _)| k.as_str());
                let at = by_key.binary_search_by(|&i| key_at(i).cmp(&Some(key))).ok();
                at.and_then(|p| by_key.get(p)).and_then(|&i| self.kvs.get(i))
            }
        };
        found.map(|(_, v)| v)
    }
}

impl<'a> MapRef<'a> {
    pub(crate) fn len(&self) -> usize {
        match self {
            MapRef::Borrowed(m) => m.len(),
            MapRef::Owned(m, _) => m.kvs.len(),
            MapRef::Const(kvs) => kvs.len(),
        }
    }

    pub(crate) fn get(&self, key: &str) -> Option<Value<'a>> {
        match self {
            MapRef::Borrowed(m) => m.get(key),
            MapRef::Owned(m, _) => m.get(key).cloned(),
            MapRef::Const(kvs) => kvs.iter().find(|(k, _)| &**k == key).map(|(_, v)| Value::from_const(v)),
        }
    }

    /// The entries in order.
    pub(crate) fn entries(&self) -> Vec<(Str<'a>, Value<'a>)> {
        let mut out = Vec::with_capacity(self.len());
        self.for_each(&mut |k, v| {
            out.push((k, v));
            ControlFlow::Continue(())
        });
        out
    }

    /// Visit entries in order until `f` breaks. Keeping a key costs no copy: it is
    /// borrowed from the facts or shared, so it needs no charge to `max_alloc`.
    pub(crate) fn for_each(&self, f: &mut dyn FnMut(Str<'a>, Value<'a>) -> ControlFlow<()>) {
        match self {
            MapRef::Borrowed(m) => m.for_each(&mut |k, v| f(Str::Borrowed(k), v)),
            MapRef::Owned(m, _) => {
                for (k, v) in m.kvs.iter() {
                    if f(k.clone(), v.clone()).is_break() {
                        break;
                    }
                }
            }
            MapRef::Const(kvs) => {
                for (k, v) in kvs.iter() {
                    if f(Str::Shared(k.clone()), Value::from_const(v)).is_break() {
                        break;
                    }
                }
            }
        }
    }
}

impl<'a> Value<'a> {
    pub(crate) const NIL: Value<'static> = Value(Repr::Nil);

    pub(crate) const fn bool(b: bool) -> Self {
        Value(Repr::Bool(b))
    }

    pub(crate) const fn int(n: i64) -> Self {
        Value(Repr::Int(n))
    }

    pub(crate) const fn float(x: f64) -> Self {
        Value(Repr::Float(x))
    }

    /// A timestamp in UTC.
    pub(crate) const fn time(t: jiff::Timestamp) -> Self {
        Value(Repr::Time(t, jiff::tz::TimeZone::UTC))
    }

    /// A duration.
    pub(crate) const fn duration(d: jiff::SignedDuration) -> Self {
        Value(Repr::Duration(d))
    }

    /// A decimal.
    #[cfg(feature = "decimal")]
    pub(crate) const fn decimal(d: rust_decimal::Decimal) -> Self {
        Value(Repr::Decimal(d))
    }

    /// A computed array.
    pub(crate) fn array(xs: Vec<Value<'a>>) -> Self {
        let depth = nesting(xs.iter());
        Value(Repr::Array(Seq::Owned(Arc::from(xs), depth)))
    }

    /// A map built during evaluation: insertion order, unique keys. A key is a string
    /// the rule already has, shared, or a `Text`'s, which was charged.
    pub(crate) fn map(kvs: Vec<(Str<'a>, Value<'a>)>) -> Self {
        let depth = nesting(kvs.iter().map(|(_, v)| v));
        Value(Repr::Map(MapRef::Owned(Rc::new(OwnedMap::new(kvs)), depth)))
    }

    /// How deeply containers built during evaluation nest inside this value: 0 for a
    /// scalar, 1 for a container of facts or constants (their depth is bounded by
    /// the schema and the rule's syntax). Only `reduce` can nest values without a
    /// bound, so it checks this against [`MAX_VALUE_DEPTH`].
    pub(crate) fn depth(&self) -> u16 {
        match &self.0 {
            Repr::Array(Seq::Owned(_, d)) | Repr::Map(MapRef::Owned(_, d)) => *d,
            Repr::Array(_) | Repr::Map(_) => 1,
            _ => 0,
        }
    }

    /// A folded constant or literal. Constants are part of the rule, so building one
    /// is not charged to the budget.
    pub(crate) fn from_const(c: &Const) -> Value<'static> {
        Value(match c {
            Const::Nil => Repr::Nil,
            Const::Bool(b) => Repr::Bool(*b),
            Const::Int(n) => Repr::Int(*n),
            Const::Float(x) => Repr::Float(*x),
            #[cfg(feature = "decimal")]
            Const::Decimal(d) => Repr::Decimal(*d),
            Const::Str(s) => Repr::Str(Str::Shared(s.clone())),
            Const::Bytes(b) => Repr::Bytes(Bytes::Shared(b.clone())),
            Const::Time(t, z) => Repr::Time(*t, z.clone()),
            Const::Duration(d) => Repr::Duration(*d),
            Const::Location(z) => Repr::Location(z.clone()),
            Const::Array(xs) => Repr::Array(Seq::Const(xs.clone())),
            Const::Map(kvs) => Repr::Map(MapRef::Const(kvs.clone())),
        })
    }

    /// The value as a constant, for the folder. `None` for what a constant cannot
    /// hold: a struct, a range (kept lazy), anything borrowed from facts, or more
    /// than [`MAX_CONST_ELEMENTS`] elements. A constant is a tree, so a value shared
    /// several times counts once per reference.
    pub(crate) fn to_const(&self) -> Option<Const> {
        self.to_const_within(&mut MAX_CONST_ELEMENTS.clone())
    }

    fn to_const_within(&self, budget: &mut usize) -> Option<Const> {
        *budget = budget.checked_sub(1)?;
        Some(match &self.0 {
            Repr::Nil => Const::Nil,
            Repr::Bool(b) => Const::Bool(*b),
            Repr::Int(n) => Const::Int(*n),
            Repr::Float(x) => Const::Float(*x),
            #[cfg(feature = "decimal")]
            Repr::Decimal(d) => Const::Decimal(*d),
            Repr::Str(Str::Shared(s)) => Const::Str(s.clone()),
            Repr::Bytes(Bytes::Shared(b)) => Const::Bytes(b.clone()),
            Repr::Time(t, z) => Const::Time(*t, z.clone()),
            Repr::Duration(d) => Const::Duration(*d),
            Repr::Location(z) => Const::Location(z.clone()),
            Repr::Array(Seq::Const(xs)) => Const::Array(xs.clone()),
            Repr::Array(Seq::Owned(xs, _)) => {
                Const::Array(xs.iter().map(|x| x.to_const_within(budget)).collect::<Option<_>>()?)
            }
            Repr::Map(MapRef::Const(kvs)) => Const::Map(kvs.clone()),
            Repr::Map(MapRef::Owned(m, _)) => Const::Map(
                m.kvs
                    .iter()
                    .map(|(k, v)| match k {
                        Str::Shared(k) => Some((k.clone(), v.to_const_within(budget)?)),
                        Str::Borrowed(_) => None,
                    })
                    .collect::<Option<_>>()?,
            ),
            Repr::Str(Str::Borrowed(_))
            | Repr::Bytes(Bytes::Borrowed(_))
            | Repr::Array(Seq::Borrowed(_) | Seq::Range { .. })
            | Repr::Map(MapRef::Borrowed(_))
            | Repr::Object(_) => return None,
        })
    }

    pub(crate) fn as_bool(&self) -> Option<bool> {
        match self.0 {
            Repr::Bool(b) => Some(b),
            _ => None,
        }
    }

    pub(crate) fn as_int(&self) -> Option<i64> {
        match self.0 {
            Repr::Int(n) => Some(n),
            _ => None,
        }
    }

    pub(crate) fn as_float(&self) -> Option<f64> {
        match self.0 {
            Repr::Float(x) => Some(x),
            _ => None,
        }
    }

    pub(crate) fn as_str(&self) -> Option<&str> {
        match &self.0 {
            Repr::Str(s) => Some(s.as_str()),
            _ => None,
        }
    }

    pub(crate) fn as_bytes(&self) -> Option<&[u8]> {
        match &self.0 {
            Repr::Bytes(b) => Some(b.as_slice()),
            _ => None,
        }
    }

    /// The instant of a time, without its zone.
    pub(crate) fn as_time(&self) -> Option<jiff::Timestamp> {
        match self.0 {
            Repr::Time(t, _) => Some(t),
            _ => None,
        }
    }

    pub(crate) fn as_zoned(&self) -> Option<(jiff::Timestamp, &jiff::tz::TimeZone)> {
        match &self.0 {
            Repr::Time(t, z) => Some((*t, z)),
            _ => None,
        }
    }

    pub(crate) fn as_location(&self) -> Option<&jiff::tz::TimeZone> {
        match &self.0 {
            Repr::Location(z) => Some(z),
            _ => None,
        }
    }

    pub(crate) fn as_duration(&self) -> Option<jiff::SignedDuration> {
        match self.0 {
            Repr::Duration(d) => Some(d),
            _ => None,
        }
    }

    #[cfg(feature = "decimal")]
    pub(crate) fn as_decimal(&self) -> Option<rust_decimal::Decimal> {
        match self.0 {
            Repr::Decimal(d) => Some(d),
            _ => None,
        }
    }

    pub(crate) fn as_seq(&self) -> Option<&Seq<'a>> {
        match &self.0 {
            Repr::Array(s) => Some(s),
            _ => None,
        }
    }

    /// The string, borrowed or shared as the value holds it.
    pub(crate) fn to_str(&self) -> Option<Str<'a>> {
        match &self.0 {
            Repr::Str(s) => Some(s.clone()),
            _ => None,
        }
    }

    pub(crate) fn as_map(&self) -> Option<&MapRef<'a>> {
        match &self.0 {
            Repr::Map(m) => Some(m),
            _ => None,
        }
    }

    pub(crate) fn is_nil(&self) -> bool {
        matches!(self.0, Repr::Nil)
    }

    /// What copying this value out (a rule's result, a value in a report) builds: one
    /// per element, entry or field, and one per byte of each string, bytes value, map
    /// key and field name. The copy is a tree, so a value is counted once per
    /// reference, whether the rule or the host holds it. Counting stops past `limit`,
    /// and past `MAX_WALK_DEPTH`, where the copy stops too.
    pub(crate) fn copied_size(&self, limit: u64) -> u64 {
        let mut n = 0u64;
        count_copied(self, limit, &mut n, Depth::TOP);
        n
    }

    /// Whether this is one string or bytes value that the rule does not borrow from
    /// the facts.
    pub(crate) fn is_shared_text(&self) -> bool {
        matches!(self.0, Repr::Str(Str::Shared(_)) | Repr::Bytes(Bytes::Shared(_)))
    }

    /// Borrow a derived struct.
    pub fn object(o: &'a dyn Object) -> Self {
        Value(Repr::Object(o))
    }

    /// Runtime tag, for `any` dispatch through `dictum_check::resolve`.
    pub(crate) fn tag(&self) -> dictum_check::Tag {
        use dictum_check::Tag;
        match &self.0 {
            Repr::Nil => Tag::Nil,
            Repr::Bool(_) => Tag::Bool,
            Repr::Int(_) => Tag::Int,
            Repr::Float(_) => Tag::Float,
            #[cfg(feature = "decimal")]
            Repr::Decimal(_) => Tag::Decimal,
            Repr::Str(_) => Tag::String,
            Repr::Bytes(_) => Tag::Bytes,
            Repr::Time(..) => Tag::Time,
            Repr::Duration(_) => Tag::Duration,
            Repr::Location(_) => Tag::Location,
            Repr::Array(_) => Tag::Array,
            Repr::Map(_) => Tag::Map,
            Repr::Object(_) => Tag::Struct,
        }
    }
}

/// Must count everything `Dynamic::copy_of` builds. Each visit but the first is paid
/// for by its container's length, so counting visits at most `limit` values.
fn count_copied(v: &Value<'_>, limit: u64, n: &mut u64, depth: Depth) {
    let add = |n: &mut u64, k: usize| *n = n.saturating_add(u64::try_from(k).unwrap_or(u64::MAX));
    let child = |x: &Value<'_>, n: &mut u64| {
        if let Some(inner) = depth.deeper() {
            count_copied(x, limit, n, inner);
        }
    };
    match &v.0 {
        Repr::Nil
        | Repr::Bool(_)
        | Repr::Int(_)
        | Repr::Float(_)
        | Repr::Time(..)
        | Repr::Duration(_)
        | Repr::Location(_) => {}
        #[cfg(feature = "decimal")]
        Repr::Decimal(_) => {}
        Repr::Str(s) => add(n, s.as_str().len()),
        Repr::Bytes(b) => add(n, b.as_slice().len()),
        Repr::Array(s @ Seq::Range { .. }) => add(n, s.len()),
        Repr::Array(s) => {
            add(n, s.len());
            for x in s.iter() {
                if *n > limit {
                    return;
                }
                child(&x, n);
            }
        }
        Repr::Map(m) => {
            add(n, m.len());
            m.for_each(&mut |k, x| {
                add(n, k.as_str().len());
                if *n > limit {
                    return ControlFlow::Break(());
                }
                child(&x, n);
                ControlFlow::Continue(())
            });
        }
        Repr::Object(o) => {
            let fields = o.desc().fields();
            add(n, fields.len());
            for (i, f) in fields.iter().enumerate() {
                add(n, f.name().len());
                if *n > limit {
                    return;
                }
                let x = u16::try_from(i).map_or_else(|_| missing_field(), |i| o.field(FieldId::new(i)));
                child(&x, n);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_map_gives_its_keys_without_copying_them() {
        fn key_of<'a>(m: &Value<'a>) -> Str<'a> {
            let mut found = None;
            m.as_map().unwrap().for_each(&mut |k, _| {
                found = Some(k);
                ControlFlow::Break(())
            });
            found.unwrap()
        }

        let mut host = crate::DynMap::new();
        host.insert("gift", crate::Dynamic::Nil);
        let mut host_key = None;
        MapView::for_each(&host, &mut |k, _| {
            host_key = Some(k.as_ptr());
            ControlFlow::Break(())
        });
        let borrowed = Value(Repr::Map(MapRef::Borrowed(&host)));
        assert_eq!(Some(key_of(&borrowed).as_str().as_ptr()), host_key);

        // A computed map shares the string its key came from, and so does reading it.
        let text: Arc<str> = Arc::from("gift");
        let from = Value(Repr::Str(Str::Shared(text.clone())));
        let computed = Value::map(alloc::vec![(from.to_str().unwrap(), Value::NIL)]);
        assert_eq!(key_of(&computed).as_str().as_ptr(), text.as_ptr());
        let constant = Value::from_const(&computed.to_const().unwrap());
        assert_eq!(key_of(&constant).as_str().as_ptr(), text.as_ptr());
    }
}
