//! Emits C that works on values in their canonical ABI memory layout.
//!
//! Blood code only ever reads and writes that layout. The C shims use this
//! module to turn it into flat core wasm values and back, and to release what a
//! block of memory still owns. Blood targets wasm32 only, so pointers and
//! lengths are plain `i32`s here.

use std::fmt::Write as _;
use wit_bindgen_core::wit_parser::abi::{FlatTypes, WasmType};
use wit_bindgen_core::wit_parser::{
    ArchitectureSize, FlagsRepr, Handle, Int, Resolve, SizeAlign, Type, TypeDefKind, TypeId,
};
use wit_bindgen_core::{Source, uwrite, uwriteln};

/// Core wasm types after resolving pointers and lengths for wasm32.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Core {
    I32,
    I64,
    F32,
    F64,
}

impl Core {
    pub fn c_type(self) -> &'static str {
        match self {
            Core::I32 => "int32_t",
            Core::I64 => "int64_t",
            Core::F32 => "float",
            Core::F64 => "double",
        }
    }
}

impl From<WasmType> for Core {
    fn from(ty: WasmType) -> Core {
        match ty {
            WasmType::I32 | WasmType::Pointer | WasmType::Length => Core::I32,
            WasmType::I64 | WasmType::PointerOrI64 => Core::I64,
            WasmType::F32 => Core::F32,
            WasmType::F64 => Core::F64,
        }
    }
}

/// The layout classes of the canonical ABI, with aliases resolved.
pub enum Shape {
    /// One flat value, stored in memory as the given C type.
    Scalar(&'static str),
    /// `count` 32-bit words.
    Words(usize),
    /// A pointer and an element count. An element is laid out as a record of
    /// these types: one for a list, the key and the value for a map.
    List(Vec<Type>),
    /// A resource, stream or future handle. The id is that of the handle type.
    Handle { ty: TypeId, owned: bool },
    /// Records, tuples and fixed-length lists.
    Fields(Vec<Type>),
    /// Variants, enums, options and results.
    Cases(Int, Vec<Option<Type>>),
}

pub fn shape(resolve: &Resolve, ty: &Type) -> Shape {
    let id = match ty {
        Type::Bool | Type::U8 => return Shape::Scalar("uint8_t"),
        Type::S8 => return Shape::Scalar("int8_t"),
        Type::U16 => return Shape::Scalar("uint16_t"),
        Type::S16 => return Shape::Scalar("int16_t"),
        Type::U32 | Type::S32 | Type::Char | Type::ErrorContext => {
            return Shape::Scalar("int32_t");
        }
        Type::U64 | Type::S64 => return Shape::Scalar("int64_t"),
        Type::F32 => return Shape::Scalar("float"),
        Type::F64 => return Shape::Scalar("double"),
        Type::String => return Shape::List(vec![Type::U8]),
        Type::Id(id) => *id,
    };
    match &resolve.types[id].kind {
        TypeDefKind::Type(ty) => shape(resolve, ty),
        TypeDefKind::Record(r) => Shape::Fields(r.fields.iter().map(|f| f.ty).collect()),
        TypeDefKind::Tuple(t) => Shape::Fields(t.types.clone()),
        TypeDefKind::FixedLengthList(ty, n) => Shape::Fields(vec![*ty; *n as usize]),
        TypeDefKind::List(ty) => Shape::List(vec![*ty]),
        TypeDefKind::Map(k, v) => Shape::List(vec![*k, *v]),
        TypeDefKind::Flags(f) => match f.repr() {
            FlagsRepr::U8 => Shape::Scalar("uint8_t"),
            FlagsRepr::U16 => Shape::Scalar("uint16_t"),
            FlagsRepr::U32(n) => Shape::Words(n),
        },
        TypeDefKind::Enum(e) => Shape::Cases(e.tag(), vec![None; e.cases.len()]),
        TypeDefKind::Variant(v) => Shape::Cases(v.tag(), v.cases.iter().map(|c| c.ty).collect()),
        TypeDefKind::Option(ty) => Shape::Cases(Int::U8, vec![None, Some(*ty)]),
        TypeDefKind::Result(r) => Shape::Cases(Int::U8, vec![r.ok, r.err]),
        TypeDefKind::Handle(Handle::Borrow(_)) => Shape::Handle {
            ty: id,
            owned: false,
        },
        TypeDefKind::Handle(Handle::Own(_)) | TypeDefKind::Future(_) | TypeDefKind::Stream(_) => {
            Shape::Handle {
                ty: id,
                owned: true,
            }
        }
        TypeDefKind::Resource | TypeDefKind::Unknown => unreachable!(),
    }
}

/// The flat types of `ty`, or `None` when there are more than `max`.
pub fn flat(resolve: &Resolve, ty: &Type, max: usize) -> Option<Vec<Core>> {
    let mut storage = vec![WasmType::I32; max];
    let mut flat = FlatTypes::new(&mut storage);
    resolve
        .push_flat(ty, &mut flat)
        .then(|| flat.to_vec().into_iter().map(Core::from).collect())
}

/// Whether a value owns heap memory, and whether it owns handles.
pub fn owns(resolve: &Resolve, ty: &Type) -> (bool, bool) {
    let any = |tys: &mut dyn Iterator<Item = &Type>| {
        tys.fold((false, false), |(memory, handles), ty| {
            let (m, h) = owns(resolve, ty);
            (memory | m, handles | h)
        })
    };
    match shape(resolve, ty) {
        Shape::Scalar(..) | Shape::Words(_) => (false, false),
        Shape::Handle { owned, .. } => (false, owned),
        Shape::List(elem) => (true, any(&mut elem.iter()).1),
        Shape::Fields(tys) => any(&mut tys.iter()),
        Shape::Cases(_, tys) => any(&mut tys.iter().flatten()),
    }
}

/// Converts between the types that variant cases share a flat slot as. The
/// `rt_*` helpers reinterpret bits and are defined in the runtime header.
fn cast(expr: &str, from: Core, to: Core) -> String {
    use Core::*;
    match (from, to) {
        (I32, I32) | (I64, I64) | (F32, F32) | (F64, F64) => expr.to_string(),
        (I32, I64) => format!("(int64_t)(uint32_t)({expr})"),
        (I64, I32) => format!("(int32_t)({expr})"),
        (F32, I32) => format!("rt_f2i({expr})"),
        (I32, F32) => format!("rt_i2f({expr})"),
        (F64, I64) => format!("rt_d2l({expr})"),
        (I64, F64) => format!("rt_l2d({expr})"),
        (F32, I64) => format!("(int64_t)(uint32_t)rt_f2i({expr})"),
        (I64, F32) => format!("rt_i2f((int32_t)({expr}))"),
        (F64, I32 | F32) | (I32 | F32, F64) => unreachable!("not joined by the canonical ABI"),
    }
}

fn int(tag: Int) -> &'static str {
    match tag {
        Int::U8 => "uint8_t",
        Int::U16 => "uint16_t",
        Int::U32 => "uint32_t",
        Int::U64 => unreachable!(),
    }
}

/// Writes C statements for one function body. `base` arguments are C
/// expressions of type `uint8_t *`.
pub struct Emit<'a> {
    pub resolve: &'a Resolve,
    pub sizes: &'a SizeAlign,
    /// Names the C function that drops a handle of the given handle type.
    pub drop_fn: &'a dyn Fn(TypeId) -> String,
    pub src: Source,
    tmp: usize,
}

impl<'a> Emit<'a> {
    pub fn new(
        resolve: &'a Resolve,
        sizes: &'a SizeAlign,
        drop_fn: &'a dyn Fn(TypeId) -> String,
    ) -> Self {
        Emit {
            resolve,
            sizes,
            drop_fn,
            src: Source::default(),
            tmp: 0,
        }
    }

    fn tmp(&mut self, prefix: &str) -> String {
        self.tmp += 1;
        format!("{prefix}{}", self.tmp)
    }

    fn fields(&self, tys: &[Type]) -> Vec<(usize, Type)> {
        self.sizes
            .field_offsets(tys)
            .into_iter()
            .map(|(offset, ty)| (offset.size_wasm32(), *ty))
            .collect()
    }

    fn payload(&self, tag: Int, cases: &[Option<Type>]) -> usize {
        let offset: ArchitectureSize = self
            .sizes
            .payload_offset(tag, cases.iter().map(|c| c.as_ref()));
        offset.size_wasm32()
    }

    /// The types of the flat slots that all cases share, after the tag.
    fn joined(&self, ty: &Type) -> Vec<Core> {
        let flat = flat(self.resolve, ty, Resolve::MAX_FLAT_PARAMS)
            .expect("only values that fit into flat parameters are flattened");
        flat[1..].to_vec()
    }

    /// Reads the value at `base + offset` and appends its flat values to `out`.
    pub fn load(&mut self, ty: &Type, base: &str, offset: usize, out: &mut Vec<String>) {
        match shape(self.resolve, ty) {
            Shape::Scalar(c) => out.push(format!("*({c} *)({base} + {offset})")),
            Shape::Handle { .. } => out.push(format!("*(int32_t *)({base} + {offset})")),
            Shape::Words(n) => {
                for i in 0..n {
                    out.push(format!("*(int32_t *)({base} + {})", offset + i * 4));
                }
            }
            Shape::List(_) => {
                out.push(format!("*(int32_t *)({base} + {offset})"));
                out.push(format!("*(int32_t *)({base} + {})", offset + 4));
            }
            Shape::Fields(tys) => {
                for (o, ty) in self.fields(&tys) {
                    self.load(&ty, base, offset + o, out);
                }
            }
            Shape::Cases(tag, cases) => {
                let tag_expr = format!("*({} *)({base} + {offset})", int(tag));
                out.push(tag_expr.clone());
                let joined = self.joined(ty);
                if joined.is_empty() {
                    return;
                }
                let slots = joined.iter().map(|_| self.tmp("v")).collect::<Vec<_>>();
                for (slot, core) in slots.iter().zip(&joined) {
                    uwriteln!(self.src, "{} {slot} = 0;", core.c_type());
                }
                let payload = offset + self.payload(tag, &cases);
                uwriteln!(self.src, "switch ({tag_expr}) {{");
                for (i, case) in cases.iter().enumerate() {
                    let Some(case) = case else { continue };
                    let cores = flat(self.resolve, case, joined.len()).unwrap();
                    if cores.is_empty() {
                        continue;
                    }
                    uwriteln!(self.src, "case {i}: {{");
                    let mut values = Vec::new();
                    self.load(case, base, payload, &mut values);
                    for (n, value) in values.iter().enumerate() {
                        let value = cast(value, cores[n], joined[n]);
                        uwriteln!(self.src, "{} = {value};", slots[n]);
                    }
                    uwriteln!(self.src, "break;\n}}");
                }
                uwriteln!(self.src, "}}");
                out.extend(slots);
            }
        }
    }

    /// Writes the next flat values of `args` to `base + offset`.
    pub fn store(
        &mut self,
        ty: &Type,
        base: &str,
        offset: usize,
        args: &mut dyn Iterator<Item = String>,
    ) {
        let mut put = |src: &mut Source, c: &str, offset: usize| {
            let value = args.next().expect("a flat value for every slot");
            uwriteln!(src, "*({c} *)({base} + {offset}) = {value};");
            value
        };
        match shape(self.resolve, ty) {
            Shape::Scalar(c) => {
                put(&mut self.src, c, offset);
            }
            Shape::Handle { .. } => {
                put(&mut self.src, "int32_t", offset);
            }
            Shape::Words(n) => {
                for i in 0..n {
                    put(&mut self.src, "int32_t", offset + i * 4);
                }
            }
            Shape::List(_) => {
                put(&mut self.src, "int32_t", offset);
                put(&mut self.src, "int32_t", offset + 4);
            }
            Shape::Fields(tys) => {
                for (o, ty) in self.fields(&tys) {
                    self.store(&ty, base, offset + o, args);
                }
            }
            Shape::Cases(tag, cases) => {
                let tag_value = put(&mut self.src, int(tag), offset);
                let joined = self.joined(ty);
                if joined.is_empty() {
                    return;
                }
                let slots = (&mut *args).take(joined.len()).collect::<Vec<_>>();
                let payload = offset + self.payload(tag, &cases);
                uwriteln!(self.src, "switch ({tag_value}) {{");
                for (i, case) in cases.iter().enumerate() {
                    let Some(case) = case else { continue };
                    let cores = flat(self.resolve, case, joined.len()).unwrap();
                    if cores.is_empty() {
                        continue;
                    }
                    let mut values = cores
                        .iter()
                        .enumerate()
                        .map(|(n, core)| cast(&slots[n], joined[n], *core))
                        .collect::<Vec<_>>()
                        .into_iter();
                    uwriteln!(self.src, "case {i}: {{");
                    self.store(case, base, payload, &mut values);
                    uwriteln!(self.src, "break;\n}}");
                }
                uwriteln!(self.src, "}}");
            }
        }
    }

    /// Frees the heap memory of the value at `base + offset`. The generated
    /// code also drops the value's handles when the C variable `handles` is
    /// true; it is false when the handles have moved to someone else.
    pub fn free(&mut self, ty: &Type, base: &str, offset: usize) {
        if owns(self.resolve, ty) == (false, false) {
            return;
        }
        match shape(self.resolve, ty) {
            Shape::Scalar(..) | Shape::Words(_) => {}
            Shape::Handle { ty, .. } => {
                let drop_fn = (self.drop_fn)(ty);
                uwriteln!(
                    self.src,
                    "if (handles) {drop_fn}(*(uint32_t *)({base} + {offset}));"
                );
            }
            Shape::List(elem) => {
                let size = self.sizes.record(&elem).size.size_wasm32();
                let (ptr, len) = (self.tmp("p"), self.tmp("n"));
                uwriteln!(
                    self.src,
                    "uint8_t *{ptr} = *(uint8_t **)({base} + {offset});
                     uint32_t {len} = *(uint32_t *)({base} + {});",
                    offset + 4
                );
                if elem
                    .iter()
                    .any(|ty| owns(self.resolve, ty) != (false, false))
                {
                    let (i, item) = (self.tmp("i"), self.tmp("e"));
                    uwrite!(
                        self.src,
                        "for (uint32_t {i} = 0; {i} < {len}; {i}++) {{
                             uint8_t *{item} = {ptr} + {i} * {size};\n"
                    );
                    for (o, ty) in self.fields(&elem) {
                        self.free(&ty, &item, o);
                    }
                    uwriteln!(self.src, "}}");
                }
                uwriteln!(self.src, "rt_free({ptr}, {len} * {size});");
            }
            Shape::Fields(tys) => {
                for (o, ty) in self.fields(&tys) {
                    self.free(&ty, base, offset + o);
                }
            }
            Shape::Cases(tag, cases) => {
                let payload = offset + self.payload(tag, &cases);
                uwriteln!(self.src, "switch (*({} *)({base} + {offset})) {{", int(tag));
                for (i, case) in cases.iter().enumerate() {
                    let Some(case) = case else { continue };
                    if owns(self.resolve, case) == (false, false) {
                        continue;
                    }
                    uwriteln!(self.src, "case {i}: {{");
                    self.free(case, base, payload);
                    uwriteln!(self.src, "break;\n}}");
                }
                uwriteln!(self.src, "}}");
            }
        }
    }
}
