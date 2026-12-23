//! Emits Blood that converts values from and to the canonical memory layout.
//!
//! A type that holds an owned handle is linear in Blood, so it is moved into
//! `lower`. All other values are borrowed.

use crate::abi::owns;
use anyhow::{Result, bail};
use heck::ToUpperCamelCase;
use std::collections::HashMap;
use wit_bindgen_core::dealias;
use wit_bindgen_core::wit_parser::{
    FlagsRepr, Handle, Int, Resolve, SizeAlign, Type, TypeDefKind, TypeId,
};

pub struct Values<'a> {
    pub resolve: &'a Resolve,
    pub sizes: &'a SizeAlign,
    /// Full Blood paths of records, variants, enums, flags, resources, streams
    /// and futures, by their dealiased id.
    pub names: &'a HashMap<TypeId, String>,
    tmp: usize,
}

/// `p + offset` as a Blood expression.
pub fn at(p: &str, offset: usize) -> String {
    match offset {
        0 => p.to_string(),
        _ => format!("{p} + {offset}"),
    }
}

fn int(tag: Int) -> &'static str {
    match tag {
        Int::U8 => "u8",
        Int::U16 => "u16",
        Int::U32 => "u32",
        Int::U64 => unreachable!(),
    }
}

/// Case names of enums and variants.
pub fn case_name(name: &str) -> String {
    name.to_upper_camel_case()
}

impl<'a> Values<'a> {
    pub fn new(
        resolve: &'a Resolve,
        sizes: &'a SizeAlign,
        names: &'a HashMap<TypeId, String>,
    ) -> Self {
        Values {
            resolve,
            sizes,
            names,
            tmp: 0,
        }
    }

    /// A new variable name. WIT names cannot end with an underscore, so it never
    /// hides a parameter.
    fn tmp(&mut self, prefix: &str) -> String {
        self.tmp += 1;
        format!("{prefix}{}_", self.tmp)
    }

    pub fn is_linear(&self, ty: &Type) -> bool {
        owns(self.resolve, ty).1
    }

    /// Whether `ty` holds a borrowed handle. Such values can only be passed to
    /// a function, so they are never lifted.
    pub fn has_borrow(&self, ty: &Type) -> bool {
        let Type::Id(id) = ty else { return false };
        let any = |ty: &Option<Type>| ty.as_ref().is_some_and(|ty| self.has_borrow(ty));
        match &self.resolve.types[dealias(self.resolve, *id)].kind {
            TypeDefKind::Handle(handle) => matches!(handle, Handle::Borrow(_)),
            TypeDefKind::Type(ty)
            | TypeDefKind::List(ty)
            | TypeDefKind::Option(ty)
            | TypeDefKind::FixedLengthList(ty, _) => self.has_borrow(ty),
            TypeDefKind::Map(k, v) => self.has_borrow(k) || self.has_borrow(v),
            TypeDefKind::Tuple(t) => t.types.iter().any(|ty| self.has_borrow(ty)),
            TypeDefKind::Record(r) => r.fields.iter().any(|f| self.has_borrow(&f.ty)),
            TypeDefKind::Variant(v) => v.cases.iter().any(|c| any(&c.ty)),
            TypeDefKind::Result(r) => any(&r.ok) || any(&r.err),
            _ => false,
        }
    }

    fn name(&self, id: TypeId) -> Result<&'a str> {
        match self.names.get(&dealias(self.resolve, id)) {
            Some(name) => Ok(name),
            None => bail!(
                "no Blood type was generated for `{}`",
                self.resolve.types[id].name.as_deref().unwrap_or("?")
            ),
        }
    }

    /// The Blood type of an owned value.
    pub fn ty(&self, ty: &Type) -> Result<String> {
        let id = match ty {
            Type::Bool => return Ok("bool".into()),
            Type::U8 => return Ok("u8".into()),
            Type::U16 => return Ok("u16".into()),
            Type::U32 => return Ok("u32".into()),
            Type::U64 => return Ok("u64".into()),
            Type::S8 => return Ok("i8".into()),
            Type::S16 => return Ok("i16".into()),
            Type::S32 => return Ok("i32".into()),
            Type::S64 => return Ok("i64".into()),
            Type::F32 => return Ok("f32".into()),
            Type::F64 => return Ok("f64".into()),
            Type::Char => return Ok("std.text.Char".into()),
            Type::String => return Ok("str".into()),
            Type::ErrorContext => bail!("`error-context` is not supported by the Blood generator"),
            Type::Id(id) => dealias(self.resolve, *id),
        };
        Ok(match &self.resolve.types[id].kind {
            TypeDefKind::Type(ty) => self.ty(ty)?,
            TypeDefKind::Record(_)
            | TypeDefKind::Variant(_)
            | TypeDefKind::Enum(_)
            | TypeDefKind::Flags(_)
            | TypeDefKind::Resource
            | TypeDefKind::Stream(_)
            | TypeDefKind::Future(_) => self.name(id)?.to_string(),
            TypeDefKind::Handle(Handle::Own(id)) => self.name(*id)?.to_string(),
            TypeDefKind::Handle(Handle::Borrow(id)) => format!("view {}", self.name(*id)?),
            TypeDefKind::Tuple(t) => match &t.types[..] {
                [] => "()".to_string(),
                // Blood has no one-element tuples.
                [ty] => self.ty(ty)?,
                tys => {
                    let tys = tys
                        .iter()
                        .map(|ty| self.ty(ty))
                        .collect::<Result<Vec<_>>>()?;
                    format!("({})", tys.join(", "))
                }
            },
            TypeDefKind::List(ty) => format!("Vec<{}>", self.ty(ty)?),
            TypeDefKind::Map(k, v) => {
                if self.is_linear(v) {
                    bail!("a `map` whose values hold handles is not supported");
                }
                if let "std.text.Char" = &self.ty(k)?[..] {
                    bail!("a `map` with `char` keys is not supported, Blood cannot hash them");
                }
                format!("Map<{}, {}>", self.ty(k)?, self.ty(v)?)
            }
            TypeDefKind::Option(ty) => format!("Option<{}>", self.ty(ty)?),
            TypeDefKind::Result(r) => {
                format!("Result<{}, {}>", self.unit(&r.ok)?, self.unit(&r.err)?)
            }
            TypeDefKind::FixedLengthList(..) => {
                bail!("fixed-length lists are not supported by the Blood generator")
            }
            TypeDefKind::Unknown => unreachable!(),
        })
    }

    pub fn unit(&self, ty: &Option<Type>) -> Result<String> {
        match ty {
            Some(ty) => self.ty(ty),
            None => Ok("()".into()),
        }
    }

    fn payload(&self, tag: Int, cases: &[Option<Type>]) -> usize {
        self.sizes
            .payload_offset(tag, cases.iter().map(|c| c.as_ref()))
            .size_wasm32()
    }

    fn fields(&self, tys: &[Type]) -> Vec<(usize, Type)> {
        self.sizes
            .field_offsets(tys)
            .into_iter()
            .map(|(offset, ty)| (offset.size_wasm32(), *ty))
            .collect()
    }

    fn elem_size(&self, tys: &[Type]) -> usize {
        self.sizes.record(tys).size.size_wasm32()
    }

    /// An expression that reads the value at `p + offset`. It copies memory and
    /// takes over handles.
    pub fn lift(&mut self, ty: &Type, p: &str, offset: usize) -> Result<String> {
        let here = at(p, offset);
        let id = match ty {
            Type::Bool => return Ok(format!("golem.Rt.get_u8({here}) != 0")),
            Type::String => return Ok(format!("golem.lift_str({here})")),
            // The conversion traps unless the host sent a Unicode scalar value.
            Type::Char => return Ok(format!("{}(golem.Rt.get_u32({here}))", self.ty(ty)?)),
            Type::Id(id) => dealias(self.resolve, *id),
            prim => return Ok(format!("golem.Rt.get_{}({here})", self.ty(prim)?)),
        };
        Ok(match &self.resolve.types[id].kind {
            TypeDefKind::Type(ty) => self.lift(ty, p, offset)?,
            TypeDefKind::Record(_)
            | TypeDefKind::Variant(_)
            | TypeDefKind::Enum(_)
            | TypeDefKind::Flags(_) => format!("{}.lift({here})", self.name(id)?),
            TypeDefKind::Handle(Handle::Own(_))
            | TypeDefKind::Stream(_)
            | TypeDefKind::Future(_) => {
                format!("{}.from_raw(golem.Rt.get_u32({here}))", self.ty(ty)?)
            }
            TypeDefKind::Tuple(t) => match self.fields(&t.types)[..] {
                [] => "()".to_string(),
                [(o, ty)] => self.lift(&ty, p, offset + o)?,
                ref fields => {
                    let items = fields
                        .iter()
                        .map(|(o, ty)| self.lift(ty, p, offset + o))
                        .collect::<Result<Vec<_>>>()?;
                    format!("({})", items.join(", "))
                }
            },
            TypeDefKind::List(elem) => {
                let (xs, b, i) = (self.tmp("xs"), self.tmp("b"), self.tmp("i"));
                let (new, push, end) = match self.is_linear(elem) {
                    true => ("new_linear", "push_linear", format!("move {xs}")),
                    false => ("new", "push", xs.clone()),
                };
                let elem_ty = self.ty(elem)?;
                let size = self.elem_size(&[*elem]);
                let item = self.lift(elem, &format!("{b} + {i} * {size}"), 0)?;
                format!(
                    "{{ let {xs} = Vec.{new}<{elem_ty}>(); let {b} = golem.Rt.get_u32({here}); \
                     for {i} in 0u32..golem.Rt.get_u32({}) {{ {xs}.{push}({item}) }}; {end} }}",
                    at(p, offset + 4)
                )
            }
            TypeDefKind::Map(k, v) => {
                let (m, b, i) = (self.tmp("m"), self.tmp("b"), self.tmp("i"));
                let map_ty = self.ty(ty)?;
                let generics = map_ty.strip_prefix("Map").unwrap();
                let entry = format!("{b} + {i} * {}", self.elem_size(&[*k, *v]));
                let value_offset = self.fields(&[*k, *v])[1].0;
                let key = self.lift(k, &entry, 0)?;
                let value = self.lift(v, &entry, value_offset)?;
                format!(
                    "{{ let {m} = Map.new{generics}(); let {b} = golem.Rt.get_u32({here}); \
                     for {i} in 0u32..golem.Rt.get_u32({}) {{ {m}.insert({key}, {value}) }}; {m} }}",
                    at(p, offset + 4)
                )
            }
            TypeDefKind::Option(some) => {
                let payload = offset + self.payload(Int::U8, &[None, Some(*some)]);
                let some = self.lift(some, p, payload)?;
                format!("if golem.Rt.get_u8({here}) == 0 {{ .None }} else {{ .Some({some}) }}")
            }
            TypeDefKind::Result(r) => {
                let payload = offset + self.payload(Int::U8, &[r.ok, r.err]);
                let ok = self.lift_unit(&r.ok, p, payload)?;
                let err = self.lift_unit(&r.err, p, payload)?;
                format!("if golem.Rt.get_u8({here}) == 0 {{ .Ok({ok}) }} else {{ .Err({err}) }}")
            }
            // Only reached for the unused `lift` of a type that has a borrow.
            TypeDefKind::Handle(Handle::Borrow(_)) => String::new(),
            TypeDefKind::FixedLengthList(..) => {
                self.ty(ty)?;
                unreachable!("`ty` reports unsupported types")
            }
            TypeDefKind::Resource | TypeDefKind::Unknown => unreachable!(),
        })
    }

    fn lift_unit(&mut self, ty: &Option<Type>, p: &str, offset: usize) -> Result<String> {
        match ty {
            Some(ty) => self.lift(ty, p, offset),
            None => Ok("()".into()),
        }
    }

    /// Statements that write the value of the expression `v` to `p + offset`.
    /// Linear values are moved out of `v`, which is then a variable.
    pub fn lower(&mut self, ty: &Type, p: &str, offset: usize, v: &str) -> Result<String> {
        let here = at(p, offset);
        let id = match ty {
            Type::Bool => {
                return Ok(format!(
                    "golem.Rt.set_u8({here}, if {v} {{ 1 }} else {{ 0 }})"
                ));
            }
            Type::String => return Ok(format!("golem.lower_str({here}, {v})")),
            Type::Char => return Ok(format!("golem.Rt.set_u32({here}, {v})")),
            Type::Id(id) => dealias(self.resolve, *id),
            prim => return Ok(format!("golem.Rt.set_{}({here}, {v})", self.ty(prim)?)),
        };
        let linear = self.is_linear(ty);
        let mv = if linear { "move " } else { "" };
        Ok(match &self.resolve.types[id].kind {
            TypeDefKind::Type(ty) => self.lower(ty, p, offset, v)?,
            TypeDefKind::Record(_)
            | TypeDefKind::Variant(_)
            | TypeDefKind::Enum(_)
            | TypeDefKind::Flags(_) => format!("{}.lower({mv}{v}, {here})", self.name(id)?),
            TypeDefKind::Handle(Handle::Own(_))
            | TypeDefKind::Stream(_)
            | TypeDefKind::Future(_) => {
                format!(
                    "golem.Rt.set_u32({here}, {}.into_raw(move {v}))",
                    self.ty(ty)?
                )
            }
            TypeDefKind::Handle(Handle::Borrow(_)) => {
                format!("golem.Rt.set_u32({here}, {v}.raw())")
            }
            TypeDefKind::Tuple(t) => {
                let fields = self.fields(&t.types);
                if let [(o, ty)] = fields[..] {
                    return self.lower(&ty, p, offset + o, v);
                }
                let mut out = Vec::new();
                if linear {
                    let vars = fields.iter().map(|_| self.tmp("x")).collect::<Vec<_>>();
                    out.push(format!("let ({}) = move {v}", vars.join(", ")));
                    for ((o, ty), var) in fields.iter().zip(&vars) {
                        out.push(self.lower(ty, p, offset + o, var)?);
                    }
                } else {
                    for (i, (o, ty)) in fields.iter().enumerate() {
                        out.push(self.lower(ty, p, offset + o, &format!("{v}.{i}"))?);
                    }
                }
                out.join("; ")
            }
            TypeDefKind::List(elem) => {
                let (b, i, x) = (self.tmp("b"), self.tmp("i"), self.tmp("x"));
                let size = self.elem_size(&[*elem]);
                let item = self.lower(elem, &format!("{b} + {i} * {size}"), 0, &x)?;
                let each = match linear {
                    true => {
                        format!("Vec.drain_with(move {v}) {{ move {x} => {item}; {i} = {i} + 1 }}")
                    }
                    false => format!("for {x} in {v} {{ {item}; {i} = {i} + 1 }}"),
                };
                format!(
                    "let {b} = golem.Rt.alloc({v}.len().to_u32() * {size}); \
                     golem.Rt.set_u32({here}, {b}); \
                     golem.Rt.set_u32({}, {v}.len().to_u32()); let {i} = 0u32; {each}",
                    at(p, offset + 4)
                )
            }
            TypeDefKind::Map(k, val) => {
                let (es, b, i, e) = (self.tmp("es"), self.tmp("b"), self.tmp("i"), self.tmp("e"));
                let size = self.elem_size(&[*k, *val]);
                let entry = format!("{b} + {i} * {size}");
                let value_offset = self.fields(&[*k, *val])[1].0;
                let key = self.lower(k, &entry, 0, &format!("{e}.0"))?;
                let value = self.lower(val, &entry, value_offset, &format!("{e}.1"))?;
                format!(
                    "let {es} = {v}.entries(); \
                     let {b} = golem.Rt.alloc({es}.len().to_u32() * {size}); \
                     golem.Rt.set_u32({here}, {b}); \
                     golem.Rt.set_u32({}, {es}.len().to_u32()); let {i} = 0u32; \
                     for {e} in {es} {{ {key}; {value}; {i} = {i} + 1 }}",
                    at(p, offset + 4)
                )
            }
            TypeDefKind::Option(some) => {
                let payload = offset + self.payload(Int::U8, &[None, Some(*some)]);
                let x = self.tmp("x");
                let some = self.lower(some, p, payload, &x)?;
                format!(
                    "match {mv}{v} {{ .None => golem.Rt.set_u8({here}, 0), \
                     .Some({x}) => {{ golem.Rt.set_u8({here}, 1); {some} }} }}"
                )
            }
            TypeDefKind::Result(r) => {
                let payload = offset + self.payload(Int::U8, &[r.ok, r.err]);
                let mut arms = Vec::new();
                for (tag, (case, ty)) in [("Ok", r.ok), ("Err", r.err)].into_iter().enumerate() {
                    let x = self.tmp("x");
                    arms.push(match ty {
                        Some(ty) => {
                            let payload = self.lower(&ty, p, payload, &x)?;
                            format!(
                                ".{case}({x}) => {{ golem.Rt.set_u8({here}, {tag}); {payload} }}"
                            )
                        }
                        None => format!(".{case}(_) => golem.Rt.set_u8({here}, {tag})"),
                    });
                }
                format!("match {mv}{v} {{ {} }}", arms.join(", "))
            }
            TypeDefKind::FixedLengthList(..) => {
                self.ty(ty)?;
                unreachable!("`ty` reports unsupported types")
            }
            TypeDefKind::Resource | TypeDefKind::Unknown => unreachable!(),
        })
    }

    /// Statements that release the handles in the linear variable `v`.
    pub fn close(&mut self, ty: &Type, v: &str) -> Result<String> {
        let Type::Id(id) = ty else { unreachable!() };
        let id = dealias(self.resolve, *id);
        Ok(match &self.resolve.types[id].kind {
            TypeDefKind::Type(ty) => self.close(ty, v)?,
            TypeDefKind::Tuple(t) if t.types.len() == 1 => self.close(&t.types[0], v)?,
            TypeDefKind::Tuple(t) => {
                let (mut vars, mut out) = (Vec::new(), Vec::new());
                for ty in &t.types {
                    if self.is_linear(ty) {
                        let x = self.tmp("x");
                        out.push(self.close(ty, &x)?);
                        vars.push(x);
                    } else {
                        vars.push("_".to_string());
                    }
                }
                format!("let ({}) = move {v}; {}", vars.join(", "), out.join("; "))
            }
            TypeDefKind::List(elem) => {
                let x = self.tmp("x");
                let item = self.close(elem, &x)?;
                format!("Vec.drain_with(move {v}) {{ move {x} => {item} }}")
            }
            TypeDefKind::Option(some) => {
                let x = self.tmp("x");
                let some = self.close(some, &x)?;
                format!("match move {v} {{ .None => (), .Some({x}) => {{ {some} }} }}")
            }
            TypeDefKind::Result(r) => {
                let mut arms = Vec::new();
                for (case, ty) in [("Ok", r.ok), ("Err", r.err)] {
                    arms.push(self.close_arm(case, &Some(ty.unwrap_or(Type::Bool)))?);
                }
                format!("match move {v} {{ {} }}", arms.join(", "))
            }
            // Handles, streams and named types have a `close` function.
            _ => format!("{}.close(move {v})", self.ty(ty)?),
        })
    }

    fn close_arm(&mut self, case: &str, ty: &Option<Type>) -> Result<String> {
        Ok(match ty {
            None => format!(".{case} => ()"),
            Some(ty) if self.is_linear(ty) => {
                format!(".{case}(x) => {{ {} }}", self.close(ty, "x")?)
            }
            Some(_) => format!(".{case}(_) => ()"),
        })
    }

    /// The `close` function of a named type that holds handles.
    fn close_fn(
        &mut self,
        id: TypeId,
        name: &str,
        field: &dyn Fn(&str) -> String,
    ) -> Result<String> {
        let body = match &self.resolve.types[id].kind {
            TypeDefKind::Record(r) => {
                let (mut vars, mut out) = (Vec::new(), Vec::new());
                for (i, f) in r.fields.iter().enumerate() {
                    if self.is_linear(&f.ty) {
                        vars.push(format!("{}: f{i}, ", field(&f.name)));
                        out.push(self.close(&f.ty, &format!("f{i}"))?);
                    }
                }
                format!(
                    "let {name} {{ {}.. }} = move v\n    {}",
                    vars.concat(),
                    out.join("\n    ")
                )
            }
            TypeDefKind::Variant(v) => {
                let arms = v
                    .cases
                    .iter()
                    .map(|c| self.close_arm(&case_name(&c.name), &c.ty))
                    .collect::<Result<Vec<_>>>()?;
                format!(
                    "match move v {{\n        {},\n    }}",
                    arms.join(",\n        ")
                )
            }
            _ => unreachable!("only records and variants can hold handles"),
        };
        Ok(format!(
            "/// Releases the handles in the value.\n\
             pub fn {name}.close(move v: {name}) needs {{ golem.Api }} {{\n    {body}\n}}\n"
        ))
    }

    /// The `lift` and `lower` functions of a named type. `field` maps WIT names
    /// to Blood field names, and `name` is the type's name in its namespace.
    pub fn conversions(
        &mut self,
        id: TypeId,
        name: &str,
        field: &dyn Fn(&str) -> String,
    ) -> Result<String> {
        let linear = self.is_linear(&Type::Id(id));
        let mv = if linear { "move " } else { "" };
        let (lift, lower) = match &self.resolve.types[id].kind {
            TypeDefKind::Record(r) => {
                let tys = r.fields.iter().map(|f| f.ty).collect::<Vec<_>>();
                let mut lift = Vec::new();
                let mut lower = Vec::new();
                if linear {
                    let names = r.fields.iter().map(|f| field(&f.name)).collect::<Vec<_>>();
                    let vars = names
                        .iter()
                        .enumerate()
                        .map(|(i, n)| format!("{n}: f{i}"))
                        .collect::<Vec<_>>();
                    lower.push(format!("let {name} {{ {} }} = move v", vars.join(", ")));
                }
                for (i, (offset, ty)) in self.fields(&tys).into_iter().enumerate() {
                    let f = field(&r.fields[i].name);
                    lift.push(format!("{f}: {}", self.lift(&ty, "p", offset)?));
                    let v = match linear {
                        true => format!("f{i}"),
                        false => format!("v.{f}"),
                    };
                    lower.push(self.lower(&ty, "p", offset, &v)?);
                }
                (
                    format!("{name} {{ {} }}", lift.join(", ")),
                    lower.join("\n    "),
                )
            }
            TypeDefKind::Flags(f) => {
                let repr = match f.repr() {
                    FlagsRepr::U8 => "u8",
                    FlagsRepr::U16 => "u16",
                    FlagsRepr::U32(1) => "u32",
                    FlagsRepr::U32(_) => unreachable!("`define_type` reports these"),
                };
                let (widen, narrow) = match repr {
                    "u32" => ("", String::new()),
                    _ => (".to_u32()", format!(".to_{repr}()")),
                };
                (
                    format!("{name} {{ bits: golem.Rt.get_{repr}(p){widen} }}"),
                    format!("golem.Rt.set_{repr}(p, v.bits{narrow})"),
                )
            }
            TypeDefKind::Enum(e) => {
                let cases = e.cases.iter().map(|c| (case_name(&c.name), None)).collect();
                self.variant(e.tag(), cases, mv)?
            }
            TypeDefKind::Variant(v) => {
                let cases = v.cases.iter().map(|c| (case_name(&c.name), c.ty)).collect();
                self.variant(v.tag(), cases, mv)?
            }
            _ => unreachable!("only named types have conversion functions"),
        };
        let lift = match self.has_borrow(&Type::Id(id)) {
            true => String::new(),
            false => format!(
                "pub fn {name}.lift(p: u32) -> {name} needs {{ golem.Api }} {{\n    {lift}\n}}\n"
            ),
        };
        let close = match linear {
            true => self.close_fn(id, name, field)?,
            false => String::new(),
        };
        Ok(format!(
            "{lift}\
             pub fn {name}.lower({mv}v: {name}, p: u32) needs {{ golem.Api }} {{\n    {lower}\n}}\n\
             {close}"
        ))
    }

    fn variant(
        &mut self,
        tag: Int,
        cases: Vec<(String, Option<Type>)>,
        mv: &str,
    ) -> Result<(String, String)> {
        let repr = int(tag);
        let tys = cases.iter().map(|(_, ty)| *ty).collect::<Vec<_>>();
        let payload = self.payload(tag, &tys);
        let (mut lift, mut lower) = (Vec::new(), Vec::new());
        for (i, (case, ty)) in cases.iter().enumerate() {
            // Blood needs a catch-all for integers. The host never sends a tag
            // that is out of range.
            let pat = match i + 1 == cases.len() {
                true => "_".to_string(),
                false => i.to_string(),
            };
            match ty {
                Some(ty) => {
                    let value = self.lift(ty, "p", payload)?;
                    lift.push(format!("{pat} => .{case}({value}),"));
                    let value = self.lower(ty, "p", payload, "x")?;
                    lower.push(format!(
                        ".{case}(x) => {{ golem.Rt.set_{repr}(p, {i}); {value} }},"
                    ));
                }
                None => {
                    lift.push(format!("{pat} => .{case},"));
                    lower.push(format!(".{case} => golem.Rt.set_{repr}(p, {i}),"));
                }
            }
        }
        let arms = |arms: Vec<String>| arms.join("\n        ");
        Ok((
            format!(
                "match golem.Rt.get_{repr}(p) {{\n        {}\n    }}",
                arms(lift)
            ),
            format!("match {mv}v {{\n        {}\n    }}", arms(lower)),
        ))
    }
}
