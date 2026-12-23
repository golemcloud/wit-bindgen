//! Generates Blood bindings for a WIT world.
//!
//! Each call passes its arguments and its result as one block of memory in the
//! canonical ABI's record layout. Blood code reads and writes these blocks
//! (`value.rs`), and a C shim per function turns them into the core wasm call
//! (`abi.rs`). The shims and `runtime/` are the only C, and everything has to
//! live in the user's package because external Blood packages cannot access raw
//! memory.

use anyhow::{Result, bail};
use heck::{ToSnakeCase, ToUpperCamelCase};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;
use wit_bindgen_core::wit_parser::abi::AbiVariant;
use wit_bindgen_core::wit_parser::{
    Docs, Function, FunctionKind, Handle, InterfaceId, Resolve, SizeAlign, Type, TypeDefKind,
    TypeId, WorldId, WorldItem, WorldKey,
};
use wit_bindgen_core::{AsyncFilterSet, Files, WorldGenerator, dealias, uwrite, uwriteln};

mod abi;
mod export;
mod value;

use abi::{Core, Emit, owns};
use value::{Values, case_name};

#[derive(Default, Debug, Clone)]
#[cfg_attr(feature = "clap", derive(clap::Parser))]
pub struct Opts {
    #[cfg_attr(feature = "clap", clap(flatten))]
    pub async_: AsyncFilterSet,

    /// Also generate a package manifest and a `user` namespace whose functions
    /// trap, as a starting point for the implementation of the exports.
    #[cfg_attr(feature = "clap", arg(long))]
    pub generate_stubs: bool,

    /// Generate bindings for a library package. Blood drops the exports of a
    /// dependency, so instead of exporting them the library gets one function
    /// `golem.entry.dispatch(export, state, args) -> u32`, which the application
    /// exports as `blood_dispatch`. The `user` functions may use SERVICE, which
    /// the application provides.
    #[cfg_attr(feature = "clap", arg(long, value_name = "SERVICE"))]
    pub library: Option<String>,
}

impl Opts {
    pub fn build(&self) -> Box<dyn WorldGenerator> {
        Box::new(Blood {
            opts: self.clone(),
            ..Blood::default()
        })
    }
}

/// One generated Blood file.
#[derive(Default)]
struct Module {
    names: HashSet<String>,
    /// Names of the generated error types, by the name they would like to have
    /// and the type they hold: two interfaces can both have a type `thing`.
    errors: HashMap<String, String>,
    src: String,
}

impl Module {
    /// Reserves `name`, or a variation of it when it is taken. WIT names cannot
    /// end with an underscore.
    fn reserve(&mut self, mut name: String) -> String {
        while !self.names.insert(name.clone()) {
            name.push('_');
        }
        name
    }
}

/// How a function's result appears in Blood.
enum Ret {
    None,
    Plain(Type),
    /// `-> ok fails { error }`. `error` is the Blood type, and `wrap` turns the
    /// lifted value into it.
    Fails {
        ok: Option<Type>,
        err: Option<Type>,
        error: String,
    },
}

#[derive(Default)]
struct Blood {
    opts: Opts,
    sizes: SizeAlign,
    /// Generated files by namespace.
    modules: BTreeMap<String, Module>,
    /// The namespace of every interface, separately for imports and exports.
    namespaces: HashMap<(WorldKey, bool), String>,
    /// Full paths of all named Blood types, by dealiased id.
    names: HashMap<TypeId, String>,
    /// C functions that drop a handle, by the dealiased id of the resource, or
    /// of the stream or future type.
    drops: HashMap<TypeId, String>,
    /// Members of the one extern service that declares all shims.
    raw: String,
    shims: String,
    /// Numbers shims, so that their names never clash.
    count: usize,
    /// The import module of a WASI clock with an async `wait-for`.
    clock: Option<String>,
    exports: export::Exports,
}

const KEYWORDS: &[&str] = &[
    "break",
    "const",
    "continue",
    "else",
    "enum",
    "false",
    "fn",
    "for",
    "if",
    "let",
    "loop",
    "match",
    "move",
    "mut",
    "namespace",
    "priv",
    "provide",
    "pub",
    "return",
    "self",
    "Self",
    "struct",
    "test",
    "true",
    "try",
    "while",
];

/// A field, parameter, function or namespace name.
fn ident(name: &str) -> String {
    let name = name.to_snake_case();
    match &name[..] {
        // These would hide the namespaces that generated code refers to.
        "golem" | "std" | "user" => format!("{name}_"),
        // WIT names a method's receiver `self`.
        "self" => "this".to_string(),
        _ if KEYWORDS.contains(&&name[..]) => format!("r#{name}"),
        _ => name,
    }
}

fn type_ident(name: &str) -> String {
    let name = name.to_upper_camel_case();
    match &name[..] {
        "Self" => "Self_".to_string(),
        // Types that generated code uses without a path.
        "Vec" | "Map" | "Option" | "Result" => format!("{name}_"),
        _ => name,
    }
}

fn docs(docs: &Docs) -> String {
    let mut out = String::new();
    for line in docs.contents.as_deref().unwrap_or("").trim_end().lines() {
        out.push_str(format!("/// {line}").trim_end());
        out.push('\n');
    }
    out
}

/// A short name for a type, used to name streams and error wrappers.
fn short_name(resolve: &Resolve, ty: &Type) -> String {
    let id = match ty {
        Type::String => return "Str".into(),
        Type::Char => return "Char".into(),
        Type::Bool => return "Bool".into(),
        Type::U8 => return "U8".into(),
        Type::U16 => return "U16".into(),
        Type::U32 => return "U32".into(),
        Type::U64 => return "U64".into(),
        Type::S8 => return "I8".into(),
        Type::S16 => return "I16".into(),
        Type::S32 => return "I32".into(),
        Type::S64 => return "I64".into(),
        Type::F32 => return "F32".into(),
        Type::F64 => return "F64".into(),
        Type::ErrorContext => return "ErrorContext".into(),
        Type::Id(id) => dealias(resolve, *id),
    };
    let opt = |ty: &Option<Type>| match ty {
        Some(ty) => short_name(resolve, ty),
        None => "Unit".to_string(),
    };
    match &resolve.types[id].kind {
        TypeDefKind::Type(ty) => short_name(resolve, ty),
        TypeDefKind::Tuple(t) => {
            let items = t.types.iter().map(|ty| short_name(resolve, ty));
            format!("{}Tuple", items.collect::<String>())
        }
        TypeDefKind::List(ty) => format!("{}List", short_name(resolve, ty)),
        TypeDefKind::Option(ty) => format!("{}Option", short_name(resolve, ty)),
        TypeDefKind::Result(r) => format!("{}{}Result", opt(&r.ok), opt(&r.err)),
        TypeDefKind::Map(k, v) => {
            format!("{}{}Map", short_name(resolve, k), short_name(resolve, v))
        }
        TypeDefKind::FixedLengthList(ty, n) => format!("{}Array{n}", short_name(resolve, ty)),
        TypeDefKind::Handle(Handle::Own(id) | Handle::Borrow(id)) => {
            short_name(resolve, &Type::Id(*id))
        }
        TypeDefKind::Stream(ty) => format!("{}Stream", opt(ty)),
        TypeDefKind::Future(ty) => format!("{}Future", opt(ty)),
        _ => type_ident(resolve.types[id].name.as_deref().unwrap_or("Anonymous")),
    }
}

/// Where a type has tuples of one item, which Blood writes like the item itself.
fn structure(resolve: &Resolve, ty: &Option<Type>) -> String {
    let Some(Type::Id(id)) = ty else {
        return "_".into();
    };
    let of = |ty: &Type| structure(resolve, &Some(*ty));
    match &resolve.types[dealias(resolve, *id)].kind {
        TypeDefKind::Tuple(t) if t.types.len() == 1 => format!("one<{}>", of(&t.types[0])),
        TypeDefKind::Tuple(t) => t.types.iter().map(of).collect::<Vec<_>>().join(","),
        TypeDefKind::List(ty) | TypeDefKind::Option(ty) => of(ty),
        TypeDefKind::FixedLengthList(ty, _) => of(ty),
        TypeDefKind::Map(k, v) => format!("{},{}", of(k), of(v)),
        TypeDefKind::Result(r) => {
            format!(
                "{},{}",
                structure(resolve, &r.ok),
                structure(resolve, &r.err)
            )
        }
        TypeDefKind::Stream(ty) | TypeDefKind::Future(ty) => structure(resolve, ty),
        _ => "_".into(),
    }
}

impl Blood {
    fn values<'a>(&'a self, resolve: &'a Resolve) -> Values<'a> {
        Values::new(resolve, &self.sizes, &self.names)
    }

    fn module(&mut self, namespace: &str) -> &mut Module {
        self.modules.entry(namespace.to_string()).or_default()
    }

    fn next(&mut self) -> usize {
        self.count += 1;
        self.count
    }

    /// Offsets and size of a block that holds `tys` as a record.
    fn block(&self, tys: &[Type]) -> (Vec<usize>, usize) {
        let offsets = self.sizes.field_offsets(tys).into_iter();
        (
            offsets.map(|(o, _)| o.size_wasm32()).collect(),
            self.sizes.record(tys).size.size_wasm32(),
        )
    }

    /// Emits a C function that frees what a block of `tys` owns, and returns
    /// its name, or `NULL` when there is nothing to free.
    fn free_fn(&mut self, resolve: &Resolve, name: &str, tys: &[Type]) -> String {
        if tys.iter().all(|ty| owns(resolve, ty) == (false, false)) {
            return "NULL".to_string();
        }
        let (offsets, _) = self.block(tys);
        let drop_fn = |id| self.drops[&resource_of(resolve, id)].clone();
        let mut emit = Emit::new(resolve, &self.sizes, &drop_fn);
        for (ty, offset) in tys.iter().zip(offsets) {
            emit.free(ty, "v", offset);
        }
        let body = String::from(emit.src);
        uwriteln!(
            self.shims,
            "static void {name}(uint8_t *v, bool handles) {{\n(void)handles;\n{body}}}"
        );
        name.to_string()
    }

    /// Emits C that reads the flat values of `tys` from the block `base`.
    fn load(&self, resolve: &Resolve, tys: &[Type], base: &str) -> (String, Vec<String>) {
        let drop_fn = |_| unreachable!();
        let mut emit = Emit::new(resolve, &self.sizes, &drop_fn);
        let mut flat = Vec::new();
        for (ty, offset) in tys.iter().zip(self.block(tys).0) {
            emit.load(ty, base, offset, &mut flat);
        }
        (emit.src.into(), flat)
    }

    /// Emits C that writes flat values to the block `base`.
    fn store(&self, resolve: &Resolve, tys: &[Type], base: &str, flat: Vec<String>) -> String {
        let drop_fn = |_| unreachable!();
        let mut emit = Emit::new(resolve, &self.sizes, &drop_fn);
        let mut flat = flat.into_iter();
        for (ty, offset) in tys.iter().zip(self.block(tys).0) {
            emit.store(ty, base, offset, &mut flat);
        }
        emit.src.into()
    }

    // ---- naming

    /// A parameter name. It must not hide a namespace, because function bodies
    /// refer to types by their full path.
    fn var(&self, name: &str) -> String {
        let name = ident(name);
        let hides = |namespace: &String| namespace.split('.').next() == Some(&name[..]);
        // The first parameter of an exported function.
        let taken = matches!(&name[..], "cx" | "state");
        match taken || self.modules.keys().any(hides) {
            true => format!("{name}_"),
            false => name,
        }
    }

    fn namespace(&self, resolve: &Resolve, key: &WorldKey, export: bool) -> String {
        let path = match key {
            WorldKey::Name(name) => ident(name),
            WorldKey::Interface(id) => {
                let iface = &resolve.interfaces[*id];
                let package = &resolve.packages[iface.package.unwrap()].name;
                let mut path = format!(
                    "{}.{}.{}",
                    // The first segment can share a name with the runtime's
                    // namespace, but not be a keyword.
                    match &package.namespace[..] {
                        "golem" => "golem".to_string(),
                        name => ident(name),
                    },
                    ident(&package.name),
                    ident(iface.name.as_ref().unwrap())
                );
                let versions = resolve.packages.iter().filter(|(_, p)| {
                    p.name.namespace == package.namespace && p.name.name == package.name
                });
                if let (true, Some(version)) = (versions.count() > 1, &package.version) {
                    let version = version.to_string().replace(['.', '-', '+'], "_");
                    path.push_str(&format!(".v{version}"));
                }
                path
            }
        };
        match export {
            true => format!("{}exports.{path}", self.root()),
            false if path.starts_with("golem.") => path,
            false => format!("{}{path}", self.root()),
        }
    }

    /// What namespaces start with. Blood lets a package that comes from
    /// elsewhere only define names below its own, and a library that contains
    /// the runtime is called `golem`.
    fn root(&self) -> &'static str {
        match self.opts.library {
            Some(_) => "golem.",
            None => "",
        }
    }

    fn name_type(&mut self, resolve: &Resolve, namespace: &str, id: TypeId) {
        if !matches!(
            resolve.types[id].kind,
            TypeDefKind::Record(_)
                | TypeDefKind::Variant(_)
                | TypeDefKind::Enum(_)
                | TypeDefKind::Flags(_)
                | TypeDefKind::Resource
        ) || self.names.contains_key(&id)
        {
            return;
        }
        let name = type_ident(resolve.types[id].name.as_ref().unwrap());
        let name = self.module(namespace).reserve(name);
        self.names.insert(id, format!("{namespace}.{name}"));
    }

    // ---- types

    fn define_type(&mut self, resolve: &Resolve, namespace: &str, id: TypeId) -> Result<()> {
        let def = &resolve.types[id];
        // Blood has no aliases, so uses name the target. Streams and futures
        // are defined together with the functions that use them.
        let path = match (&def.kind, self.names.get(&id)) {
            (TypeDefKind::Stream(_) | TypeDefKind::Future(_), _) | (_, None) => return Ok(()),
            (_, Some(path)) => path,
        };
        let name = path.rsplit('.').next().unwrap().to_string();
        let mut out = docs(&def.docs);
        let mut values = self.values(resolve);
        // Records and variants that hold handles are linear without saying so.
        // The keyword would also stop users from building them and taking them
        // apart, because it makes a type's structure private to its namespace.
        match &def.kind {
            TypeDefKind::Record(r) => {
                uwriteln_str(&mut out, &format!("pub struct {name} {{"));
                for f in &r.fields {
                    let ty = values.ty(&f.ty)?;
                    out.push_str(&indent(&docs(&f.docs)));
                    uwriteln_str(&mut out, &format!("    pub {}: {ty},", ident(&f.name)));
                }
                out.push_str("}\n");
            }
            TypeDefKind::Variant(v) => {
                uwriteln_str(&mut out, &format!("pub enum {name} {{"));
                for c in &v.cases {
                    out.push_str(&indent(&docs(&c.docs)));
                    let payload = match &c.ty {
                        Some(ty) => format!("({})", values.ty(ty)?),
                        None => String::new(),
                    };
                    uwriteln_str(&mut out, &format!("    {}{payload},", case_name(&c.name)));
                }
                out.push_str("}\n");
            }
            TypeDefKind::Enum(e) => {
                uwriteln_str(&mut out, &format!("@derive(Copy) pub enum {name} {{"));
                for c in &e.cases {
                    out.push_str(&indent(&docs(&c.docs)));
                    uwriteln_str(&mut out, &format!("    {},", case_name(&c.name)));
                }
                out.push_str("}\n");
            }
            TypeDefKind::Flags(f) => {
                if !(1..=32).contains(&f.flags.len()) {
                    bail!("flags `{name}` must have 1 to 32 members");
                }
                uwriteln_str(
                    &mut out,
                    &format!("@derive(Copy) pub struct {name} {{ pub bits: u32 }}"),
                );
                for (i, flag) in f.flags.iter().enumerate() {
                    out.push_str(&docs(&flag.docs));
                    let flag = flag.name.to_snake_case().to_uppercase();
                    uwriteln_str(
                        &mut out,
                        &format!(
                            "pub const {name}.{flag}: {name} = {name} {{ bits: {} }}",
                            1u32 << i
                        ),
                    );
                }
                uwriteln_str(
                    &mut out,
                    &format!(
                        "pub fn {name}.has(a: {name}, b: {name}) -> bool {{ a.bits & b.bits == b.bits }}\n\
                         pub fn {name}.with(a: {name}, b: {name}) -> {name} {{ {name} {{ bits: a.bits | b.bits }} }}"
                    ),
                );
            }
            TypeDefKind::Resource => {
                let drop_fn = &self.drops[&id];
                uwriteln_str(
                    &mut out,
                    &format!(
                        "pub linear struct {name} {{ priv h: u32 }}\n\
                         pub fn {name}.from_raw(h: u32) -> {name} {{ {name} {{ h }} }}\n\
                         pub fn {name}.into_raw(move r: {name}) -> u32 {{ let {name} {{ h }} = move r; h }}\n\
                         pub fn {name}.raw(r: {name}) -> u32 {{ r.h }}\n\
                         pub fn {name}.close(move r: {name}) needs {{ golem.Api }} {{ golem.raw.Raw.{drop_fn}(r.into_raw()) }}"
                    ),
                );
            }
            _ => unreachable!("only these kinds are named"),
        }
        if !matches!(def.kind, TypeDefKind::Resource) {
            out.push_str(&values.conversions(id, &name, &ident)?);
        }
        out.push('\n');
        self.module(namespace).src.push_str(&out);
        Ok(())
    }

    // ---- streams and futures

    /// Generates the types of all streams and futures in a function. Equal
    /// element types share one Blood type across the whole world.
    fn define_streams(
        &mut self,
        resolve: &Resolve,
        key: Option<&WorldKey>,
        func: &Function,
        export: bool,
        seen: &mut HashMap<String, TypeId>,
    ) -> Result<()> {
        let module = import_module(resolve, key, export);
        let found = func.find_futures_and_streams(resolve);
        for (index, id) in found.into_iter().enumerate() {
            let id = dealias(resolve, id);
            if self.names.contains_key(&id) {
                continue;
            }
            let (kind, elem) = match &resolve.types[id].kind {
                TypeDefKind::Stream(ty) => ("stream", ty),
                TypeDefKind::Future(ty) => ("future", ty),
                _ => unreachable!(),
            };
            let elem_ty = self.values(resolve).unit(elem)?;
            // The built-ins belong to one WIT type. Blood has no name for a tuple
            // of one item, so there the Blood type alone does not tell.
            let identity = format!("{kind} {elem_ty} {}", structure(resolve, elem));
            if let Some(same) = seen.get(&identity) {
                let (name, drop) = (self.names[same].clone(), self.drops[same].clone());
                self.names.insert(id, name);
                self.drops.insert(id, drop);
                continue;
            }
            // Next to the element type if it has a name, else in `golem`.
            let namespace = match elem {
                Some(Type::Id(elem)) => self
                    .names
                    .get(&resource_of(resolve, *elem))
                    .and_then(|path| path.rsplit_once('.'))
                    .map(|(namespace, _)| namespace.to_string()),
                _ => None,
            };
            let namespace = namespace.unwrap_or_else(|| "golem".to_string());
            let short = short_name(resolve, &Type::Id(id));
            let name = self.module(&namespace).reserve(short);
            self.names.insert(id, format!("{namespace}.{name}"));
            seen.insert(identity, id);
            self.define_stream(
                resolve, &module, &func.name, index, id, kind, elem, &namespace, &name,
            )?;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments, reason = "one caller")]
    fn define_stream(
        &mut self,
        resolve: &Resolve,
        module: &str,
        func: &str,
        index: usize,
        id: TypeId,
        kind: &str,
        elem: &Option<Type>,
        namespace: &str,
        name: &str,
    ) -> Result<()> {
        let n = self.next();
        let vt = format!("s{n}");
        let elems = elem.iter().copied().collect::<Vec<_>>();
        let free_item = self.free_fn(resolve, &format!("{vt}_free"), &elems);
        let size = self.block(&elems).1;
        let future = kind == "future";
        let (count, pass) = match future {
            true => ("", ""),
            false => (", uint32_t", ", n"),
        };
        uwriteln!(
            self.shims,
            r#"
            WASM_IMPORT("{module}", "[{kind}-new-{index}]{func}") extern uint64_t {vt}_new(void);
            WASM_IMPORT("{module}", "[async-lower][{kind}-read-{index}]{func}") extern uint32_t {vt}_read_(uint32_t, uint8_t *{count});
            WASM_IMPORT("{module}", "[async-lower][{kind}-write-{index}]{func}") extern uint32_t {vt}_write_(uint32_t, uint8_t *{count});
            WASM_IMPORT("{module}", "[{kind}-cancel-read-{index}]{func}") extern uint32_t {vt}_cancel_read(uint32_t);
            WASM_IMPORT("{module}", "[{kind}-cancel-write-{index}]{func}") extern uint32_t {vt}_cancel_write(uint32_t);
            WASM_IMPORT("{module}", "[{kind}-drop-readable-{index}]{func}") extern void {vt}_drop_readable(uint32_t);
            WASM_IMPORT("{module}", "[{kind}-drop-writable-{index}]{func}") extern void {vt}_drop_writable(uint32_t);
            static uint32_t {vt}_read(uint32_t h, uint8_t *b, uint32_t n) {{ (void)n; return {vt}_read_(h, b{pass}); }}
            static uint32_t {vt}_write(uint32_t h, uint8_t *b, uint32_t n) {{ (void)n; return {vt}_write_(h, b{pass}); }}
            static const rt_vt {vt} = {{ {vt}_read, {vt}_write, {vt}_cancel_read, {vt}_cancel_write, {vt}_drop_readable, {vt}_drop_writable, {free_item}, {size}, {future} }};
            uint32_t wit_{vt}_reader(uint32_t h) {{ return rt_reader(&{vt}, h); }}
            uint32_t wit_{vt}_pair(uint32_t *reader, size_t n) {{ (void)n; uint64_t p = {vt}_new(); *reader = rt_reader(&{vt}, (uint32_t)p); return rt_writer(&{vt}, (uint32_t)(p >> 32)); }}
            "#
        );
        self.drops.insert(id, format!("{vt}_drop_readable"));
        uwriteln!(
            self.raw,
            "fn {vt}_reader(h: u32) -> u32 = \"wit_{vt}_reader\";"
        );

        let mut values = self.values(resolve);
        let ty = values.unit(elem)?;
        let item = match elem {
            Some(elem) => values.lift(elem, "p", 0)?,
            None => "()".to_string(),
        };
        let bytes = matches!(elem, Some(Type::U8));
        let max = match (future, bytes) {
            (true, _) => 1,
            (false, true) => 65536,
            (false, false) => 64,
        };
        let mut out = format!(
            "/// The readable end of a `{kind}`.\n\
             pub linear struct {name} {{ priv op: golem.Op }}\n\
             pub fn {name}.from_raw(h: u32) -> {name} needs {{ golem.Api }} {{ {name} {{ op: golem.Op.of(golem.raw.Raw.{vt}_reader(h)) }} }}\n\
             /// Whether the stream can be passed on: it has not ended, and no item was\n\
             /// received that nobody took. Stops a read that is running.\n\
             pub fn {name}.is_whole(mut s: {name}) -> bool needs {{ golem.Api }} {{ s.op.touch(); golem.Rt.read_whole(s.op.id()) != 0 }}\n\
             /// Gives up the handle, to pass it on. Traps unless it `is_whole`.\n\
             pub fn {name}.into_raw(move s: {name}) -> u32 needs {{ golem.Api }} {{ let {name} {{ op }} = move s; golem.Rt.read_release(op.into_id()) }}\n\
             /// Whether a read runs that `op` or a cancelled `next` has started.\n\
             pub fn {name}.is_reading(s: {name}) -> bool needs {{ golem.Api }} {{ s.op.is_busy() }}\n\
             pub fn {name}.op(s: {name}) -> view golem.Op needs {{ golem.Api }} {{ golem.Rt.read_arm(s.op.id(), {max}); s.op }}\n\
             pub fn {name}.close(move s: {name}) needs {{ golem.Api }} {{ let {name} {{ op }} = move s; golem.Rt.read_close(op.into_id()) }}\n"
        );
        uwriteln!(
            self.raw,
            "fn {vt}_pair(mut reader: [u32]) -> u32 = \"wit_{vt}_pair\";"
        );
        let mut values = self.values(resolve);
        let linear = elem.as_ref().is_some_and(|ty| values.is_linear(ty));
        let lower = match elem {
            Some(elem) => values.lower(elem, &format!("b + i * {size}"), 0, "x")?,
            None => "let _ = x".to_string(),
        };
        // Linear items move into the write; the others are borrowed.
        let (param, fill) = match (future, linear) {
            (true, _) => (
                format!("{}x: {ty}", if linear { "move " } else { "" }),
                lower,
            ),
            (false, true) => (
                format!("move items: Vec<{ty}>"),
                format!("Vec.drain_with(move items) {{ move x => {lower}; i = i + 1 }}"),
            ),
            (false, false) => (
                format!("items: [{ty}]"),
                format!("for x in items {{ {lower}; i = i + 1 }}"),
            ),
        };
        let (doc, it, count) = match future {
            true => ("A future whose value is known.", "It is", "1"),
            false => (
                "A stream of known items.",
                "They are",
                "items.len().to_u32()",
            ),
        };
        uwriteln_str(
            &mut out,
            &format!(
                "/// {doc} {it} sent in the background, and the\n\
                 /// invocation stays open until the reader is done or gone. Only an async\n\
                 /// export can do this; in a sync one it traps.\n\
                 pub fn {name}.of({param}) -> {name} needs {{ golem.Api }} {{\n    \
                     let r = [0u32]\n    \
                     let w = golem.raw.Raw.{vt}_pair(mut r)\n    \
                     let b = golem.Rt.write_reserve(w, {count})\n    \
                     let i = 0u32\n    \
                     {fill}\n    \
                     golem.Rt.write_background(w)\n    \
                     {name} {{ op: golem.Op.of(r[0]) }}\n}}\n"
            ),
        );
        if future {
            uwriteln_str(
                &mut out,
                &format!(
                    "/// Waits for the value. It can be taken once.\n\
                     pub fn {name}.wait(mut s: {name}, mut io: golem.Io) -> {ty} needs {{ golem.Api }} fails {{ golem.Cancelled }} {{\n    \
                         s.op.touch()\n    \
                         golem.Rt.read_arm(s.op.id(), 1)\n    \
                         io.wait(s.op)?\n    \
                         assert golem.Rt.read_left(s.op.id()) == 1\n    \
                         let p = golem.Rt.read_item(s.op.id())\n    \
                         defer golem.Rt.item_free(s.op.id(), p)\n    \
                         {item}\n}}\n\
                     /// The writable end of a `future`. Its reader has to get a value, so the\n\
                     /// only way to be done with it is to `send` one.\n\
                     pub linear struct {name}Writer {{ priv op: golem.Op }}\n\
                     pub fn {name}.pair() -> ({name}Writer, {name}) needs {{ golem.Api }} {{\n    \
                         let r = [0u32]\n    \
                         let w = golem.raw.Raw.{vt}_pair(mut r)\n    \
                         ({name}Writer {{ op: golem.Op.of(w) }}, {name} {{ op: golem.Op.of(r[0]) }})\n}}\n\
                     /// Sends the value in the background, as `{name}.of` does.\n\
                     pub fn {name}Writer.send(move w: {name}Writer, {param}) needs {{ golem.Api }} {{\n    \
                         let {name}Writer {{ op }} = move w\n    \
                         let id = op.into_id()\n    \
                         let b = golem.Rt.write_reserve(id, 1)\n    \
                         let i = 0u32\n    \
                         {fill}\n    \
                         golem.Rt.write_background(id)\n}}\n"
                ),
            );
        } else {
            let pass = if linear { "move items" } else { "items" };
            let take = match bytes {
                true => format!(
                    "let out = Vec.filled(golem.Rt.read_left(s.op.id()).to_u64(), 0u8)\n    \
                     golem.Rt.load(golem.Rt.read_items(s.op.id()), mut out[..])\n    \
                     .Some(out)"
                ),
                false => format!(
                    "let out = Vec.{}<{ty}>()\n    \
                     while golem.Rt.read_left(s.op.id()) > 0 {{\n        \
                         let p = golem.Rt.read_item(s.op.id())\n        \
                         defer golem.Rt.item_free(s.op.id(), p)\n        \
                         out.push({item})\n    \
                     }}\n    \
                     .Some(move out)",
                    if linear { "new_linear" } else { "new" }
                ),
            };
            let many = format!(
                "/// All items that have arrived, at least one, or `.None` once the writer is done.\n\
                 pub fn {name}.next_many(mut s: {name}, mut io: golem.Io) -> Option<Vec<{ty}>> needs {{ golem.Api }} fails {{ golem.Cancelled }} {{\n    \
                     s.op.touch()\n    \
                     while golem.Rt.read_left(s.op.id()) == 0 {{\n        \
                         if golem.Rt.ended(s.op.id()) != 0 {{ return .None }}\n        \
                         golem.Rt.read_arm(s.op.id(), {max})\n        \
                         io.wait(s.op)?\n    \
                     }}\n    \
                     {take}\n}}\n"
            );
            uwriteln_str(
                &mut out,
                &format!(
                    "/// The next item, or `.None` once the writer is done.\n\
                     pub fn {name}.next(mut s: {name}, mut io: golem.Io) -> Option<{ty}> needs {{ golem.Api }} fails {{ golem.Cancelled }} {{\n    \
                         s.op.touch()\n    \
                         loop {{\n        \
                             if golem.Rt.read_left(s.op.id()) > 0 {{\n            \
                                 let p = golem.Rt.read_item(s.op.id())\n            \
                                 defer golem.Rt.item_free(s.op.id(), p)\n            \
                                 return .Some({item})\n        \
                             }}\n        \
                             if golem.Rt.ended(s.op.id()) != 0 {{ return .None }}\n        \
                             golem.Rt.read_arm(s.op.id(), {max})\n        \
                             io.wait(s.op)?\n        \
                             continue\n    \
                         }}\n}}\n\
                     {many}\
                     /// The writable end of a `stream`.\n\
                     pub linear struct {name}Writer {{ priv op: golem.Op }}\n\
                     pub fn {name}.pair() -> ({name}Writer, {name}) needs {{ golem.Api }} {{\n    \
                         let r = [0u32]\n    \
                         let w = golem.raw.Raw.{vt}_pair(mut r)\n    \
                         ({name}Writer {{ op: golem.Op.of(w) }}, {name} {{ op: golem.Op.of(r[0]) }})\n}}\n\
                     /// Sends all items. Returns how many were taken; fewer means that the\n\
                     /// reader is gone.\n\
                     pub fn {name}Writer.write(mut w: {name}Writer, mut io: golem.Io, {param}) -> u32 needs {{ golem.Api }} fails {{ golem.Cancelled }} {{\n    \
                         w.start({pass})\n    \
                         defer w.stop()\n    \
                         while w.left() > 0 && !w.ended() {{ io.wait(w.op())? }}\n    \
                         golem.Rt.write_sent(w.op.id())\n}}\n\
                     /// Starts to send items. For `Io.any`: wait for `op` again and again until\n\
                     /// nothing is `left` or the reader has `ended`, then `stop`.\n\
                     pub fn {name}Writer.start(mut w: {name}Writer, {param}) needs {{ golem.Api }} {{\n    \
                         w.stop()\n    \
                         let b = golem.Rt.write_reserve(w.op.id(), items.len().to_u32())\n    \
                         let i = 0u32\n    \
                         {fill}\n}}\n\
                     pub fn {name}Writer.op(w: {name}Writer) -> view golem.Op needs {{ golem.Api }} {{ golem.Rt.write_arm(w.op.id()); w.op }}\n\
                     pub fn {name}Writer.left(w: {name}Writer) -> u32 needs {{ golem.Api }} {{ golem.Rt.read_left(w.op.id()) }}\n\
                     pub fn {name}Writer.ended(w: {name}Writer) -> bool needs {{ golem.Api }} {{ golem.Rt.ended(w.op.id()) != 0 }}\n\
                     /// Takes back what was not sent.\n\
                     pub fn {name}Writer.stop(mut w: {name}Writer) needs {{ golem.Api }} {{ w.op.touch(); golem.Rt.write_flush(w.op.id()) }}\n\
                     /// Sends these last items in the background, as `{name}.of` does, and ends the\n\
                     /// stream after them. What was not sent before is lost.\n\
                     pub fn {name}Writer.end_with(move w: {name}Writer, {param}) needs {{ golem.Api }} {{\n    \
                         w.start({pass})\n    \
                         let {name}Writer {{ op }} = move w\n    \
                         golem.Rt.write_background(op.into_id())\n}}\n\
                     pub fn {name}Writer.close(move w: {name}Writer) needs {{ golem.Api }} {{ let {name}Writer {{ op }} = move w; golem.Rt.write_close(op.into_id()) }}\n"
                ),
            );
        }
        self.module(namespace).src.push_str(&out);
        Ok(())
    }

    // ---- imported functions

    /// Decides how a result appears, and defines the error type if WIT has none
    /// that Blood can use.
    fn ret(&mut self, resolve: &Resolve, namespace: &str, func: &Function) -> Result<Ret> {
        let Some(ty) = func.result else {
            return Ok(Ret::None);
        };
        let kind = match ty {
            Type::Id(id) => &resolve.types[dealias(resolve, id)].kind,
            _ => return Ok(Ret::Plain(ty)),
        };
        let TypeDefKind::Result(r) = kind else {
            return Ok(Ret::Plain(ty));
        };
        // Blood errors cannot hold linear values.
        if r.err.is_some_and(|err| owns(resolve, &err).1) {
            return Ok(Ret::Plain(ty));
        }
        let named = match r.err {
            Some(Type::Id(id)) => self.names.get(&dealias(resolve, id)).cloned(),
            _ => None,
        };
        let error = match (named, r.err) {
            (Some(path), _) => path,
            (None, err) => {
                let (name, field) = match err {
                    Some(Type::String) => ("Failed".to_string(), "pub message: str".to_string()),
                    Some(err) => (
                        format!("{}Failed", short_name(resolve, &err)),
                        format!("pub value: {}", self.values(resolve).ty(&err)?),
                    ),
                    None => ("UnitFailed".to_string(), String::new()),
                };
                let module = self.module(namespace);
                let key = format!("{name} {field}");
                let name = match module.errors.get(&key) {
                    Some(reserved) => reserved.clone(),
                    None => {
                        let reserved = module.reserve(name.clone());
                        module.errors.insert(key, reserved.clone());
                        uwriteln!(module.src, "pub struct {reserved} {{ {field} }}\n");
                        reserved
                    }
                };
                format!("{namespace}.{name}")
            }
        };
        Ok(Ret::Fails {
            ok: r.ok,
            err: r.err,
            error,
        })
    }

    /// Statements that lift a result from the block `out_`.
    fn lift_ret(&self, resolve: &Resolve, ret: &Ret) -> Result<String> {
        let mut values = self.values(resolve);
        Ok(match ret {
            Ret::None => String::new(),
            Ret::Plain(ty) => format!("{}\n", values.lift(ty, "out_", 0)?),
            Ret::Fails { ok, err, error } => {
                let payload = self
                    .sizes
                    .payload_offset(
                        wit_bindgen_core::wit_parser::Int::U8,
                        [ok.as_ref(), err.as_ref()],
                    )
                    .size_wasm32();
                let err = match err {
                    Some(err) => {
                        let value = values.lift(err, "out_", payload)?;
                        let named = match err {
                            Type::Id(id) => self.names.contains_key(&dealias(resolve, *id)),
                            _ => false,
                        };
                        match err {
                            _ if named => value,
                            Type::String => format!("{error} {{ message: {value} }}"),
                            _ => format!("{error} {{ value: {value} }}"),
                        }
                    }
                    None => format!("{error} {{}}"),
                };
                let ok = match ok {
                    Some(ok) => format!("{}\n", values.lift(ok, "out_", payload)?),
                    None => String::new(),
                };
                format!("if golem.Rt.get_u8(out_) != 0 {{ fail {err} }}\n{ok}")
            }
        })
    }

    fn param(&self, resolve: &Resolve, name: &str, ty: &Type) -> Result<String> {
        let values = self.values(resolve);
        if let Type::Id(id) = ty {
            match &resolve.types[dealias(resolve, *id)].kind {
                TypeDefKind::Handle(Handle::Borrow(id)) => {
                    return Ok(format!("{name}: {}", self.names[&dealias(resolve, *id)]));
                }
                TypeDefKind::List(elem) if !values.is_linear(ty) => {
                    // Not `[view T]`: Blood cannot turn a `Vec<T>` into one.
                    if let Type::Id(id) = elem {
                        if let TypeDefKind::Handle(Handle::Borrow(id)) =
                            &resolve.types[dealias(resolve, *id)].kind
                        {
                            return Ok(format!("{name}: [{}]", self.names[&dealias(resolve, *id)]));
                        }
                    }
                    return Ok(format!("{name}: [{}]", values.ty(elem)?));
                }
                _ => {}
            }
        }
        let mv = if values.is_linear(ty) { "move " } else { "" };
        Ok(format!("{mv}{name}: {}", values.ty(ty)?))
    }

    fn import(
        &mut self,
        resolve: &Resolve,
        key: Option<&WorldKey>,
        namespace: &str,
        func: &Function,
    ) -> Result<()> {
        let is_async = self.opts.async_.is_async(resolve, key, func, true);
        let shim = self.import_shim(resolve, key, func, is_async);

        // `Session.get` for methods, `get` for functions.
        let resource = func.kind.resource().map(|id| {
            let path = &self.names[&dealias(resolve, id)];
            path.rsplit('.').next().unwrap().to_string()
        });
        let item = match func.kind {
            FunctionKind::Constructor(_) => "new".to_string(),
            _ => ident(func.item_name()),
        };
        let item = match (&resource, &item[..]) {
            // Functions that every resource type has, and a name that Blood
            // reserves.
            (Some(_), "from_raw" | "into_raw" | "raw" | "close" | "clone") => format!("{item}_"),
            _ => item,
        };
        let path = |item: &str| match &resource {
            Some(resource) => format!("{resource}.{item}"),
            None => item.to_string(),
        };
        let name = self.module(namespace).reserve(path(&item));

        let ret = self.ret(resolve, namespace, func)?;
        let tys = func.params.iter().map(|p| p.ty).collect::<Vec<_>>();
        let (offsets, args_size) = self.block(&tys);
        let mut params = Vec::new();
        let mut lower = String::new();
        let mut pass = Vec::new();
        for (param, offset) in func.params.iter().zip(&offsets) {
            let var = self.var(&param.name);
            params.push(self.param(resolve, &var, &param.ty)?);
            let mut values = self.values(resolve);
            // Each parameter gets a scope, because its temporaries are numbered
            // from one again.
            let stmts = values.lower(&param.ty, "args_", *offset, &var)?;
            uwriteln_str(&mut lower, &format!("    {{ {stmts} }}"));
            let mv = if values.is_linear(&param.ty) {
                "move "
            } else {
                ""
            };
            pass.push(format!("{mv}{var}"));
        }
        let (result, error) = match &ret {
            Ret::None => (String::new(), None),
            Ret::Plain(ty) => (format!(" -> {}", self.values(resolve).ty(ty)?), None),
            Ret::Fails { ok, error, .. } => (
                match ok {
                    Some(ok) => format!(" -> {}", self.values(resolve).ty(ok)?),
                    None => String::new(),
                },
                Some(error.clone()),
            ),
        };
        let lift = indent(&self.lift_ret(resolve, &ret)?);
        let docs = docs(&func.docs);
        let mut out = String::new();
        if !is_async {
            let fails = match error {
                Some(error) => format!(" fails {{ {error} }}"),
                None => String::new(),
            };
            let out_size = self.block(func.result.as_slice()).1;
            uwriteln_str(
                &mut out,
                &format!(
                    "{docs}pub fn {name}({}){result} needs {{ golem.Api }}{fails} {{\n    \
                         let args_ = golem.Rt.block({args_size})\n\
                     {lower}    \
                         let out_ = golem.Rt.block({out_size})\n    \
                         golem.raw.Raw.{shim}(args_, out_)\n    \
                         defer golem.raw.Raw.{shim}_free(out_)\n\
                     {lift}}}",
                    params.join(", "),
                ),
            );
        } else {
            let start = self
                .module(namespace)
                .reserve(path(&format!("{}_start", item.trim_start_matches("r#"))));
            let call = format!(
                "{}{}",
                resource.as_deref().unwrap_or(""),
                type_ident(func.item_name())
            );
            let call = self.module(namespace).reserve(call);
            let fails = match error {
                Some(error) => format!("golem.Cancelled, {error}"),
                None => "golem.Cancelled".to_string(),
            };
            // `io_` follows the receiver, so that method syntax works.
            let mut simple = params.clone();
            let method = matches!(
                func.kind,
                FunctionKind::Method(_) | FunctionKind::AsyncMethod(_)
            );
            simple.insert(usize::from(method), "mut io_: golem.Io".to_string());
            uwriteln_str(
                &mut out,
                &format!(
                    "{docs}pub fn {name}({}){result} needs {{ golem.Api }} fails {{ {fails} }} {{\n    \
                         let call_ = {start}({})\n    \
                         defer {call}.close(move call_)\n    \
                         call_.wait(mut io_)?\n}}\n\
                     /// Starts `{name}` without waiting for it.\n\
                     pub fn {start}({}) -> {call} needs {{ golem.Api }} {{\n    \
                         let args_ = golem.Rt.block({args_size})\n\
                     {lower}    \
                         {call} {{ op: golem.Op.of(golem.raw.Raw.{shim}(args_)), taken: false }}\n}}\n\
                     /// A running call of `{name}`. Close it before the handles that were\n\
                     /// lent to it, or the instance traps.\n\
                     pub linear struct {call} {{ priv op: golem.Op, priv taken: bool }}\n\
                     pub fn {call}.op(c: {call}) -> view golem.Op {{ c.op }}\n\
                     /// Waits for the result. It can be taken once.\n\
                     pub fn {call}.wait(mut c: {call}, mut io: golem.Io){result} needs {{ golem.Api }} fails {{ {fails} }} {{\n    \
                         io.wait(c.op)?\n    \
                         assert !c.taken\n    \
                         c.taken = true\n    \
                         let out_ = golem.Rt.call_out(c.op.id())\n\
                     {lift}}}\n\
                     /// Ends the call, and cancels it if it is still running.\n\
                     pub fn {call}.close(move c: {call}) needs {{ golem.Api }} {{ let {call} {{ op, taken }} = move c; golem.Rt.call_close(op.into_id(), if taken {{ 1u32 }} else {{ 0u32 }}) }}",
                    simple.join(", "),
                    pass.join(", "),
                    params.join(", "),
                ),
            );
        }
        out.push('\n');
        self.module(namespace).src.push_str(&out);
        Ok(())
    }

    /// Emits the C side of an import and returns its name in `golem.raw.Raw`.
    fn import_shim(
        &mut self,
        resolve: &Resolve,
        key: Option<&WorldKey>,
        func: &Function,
        is_async: bool,
    ) -> String {
        let n = self.next();
        let shim = format!("f{n}");
        let module = import_module(resolve, key, false);
        let (variant, prefix) = match is_async {
            true => (AbiVariant::GuestImportAsync, "[async-lower]"),
            false => (AbiVariant::GuestImport, ""),
        };
        let sig = resolve.wasm_signature(variant, func);
        let tys = func.params.iter().map(|p| p.ty).collect::<Vec<_>>();
        let (prelude, mut flat) = match sig.indirect_params {
            true => (String::new(), vec!["(int32_t)args".to_string()]),
            false => self.load(resolve, &tys, "args"),
        };
        let c_params = sig.params.iter().map(|ty| Core::from(*ty).c_type());
        let c_params = c_params.collect::<Vec<_>>().join(", ");
        let c_result = match sig.results.first() {
            Some(ty) => Core::from(*ty).c_type(),
            None => "void",
        };
        uwriteln!(
            self.shims,
            "\nWASM_IMPORT(\"{module}\", \"{prefix}{}\") extern {c_result} {shim}({});",
            func.name,
            if c_params.is_empty() {
                "void"
            } else {
                &c_params
            }
        );
        let free_args = self.free_fn(resolve, &format!("{shim}_free_args"), &tys);
        let free_out = self.free_fn(resolve, &format!("{shim}_free_out"), func.result.as_slice());
        let out_size = self.block(func.result.as_slice()).1;
        if is_async {
            if sig.retptr {
                flat.push("(int32_t)op->out".to_string());
            }
            uwriteln!(
                self.shims,
                "uint32_t wit_{shim}(uint8_t *args) {{
                     rt_op *op = rt_call(args, {free_args}, {out_size}, {free_out});
                     {prelude}
                     return rt_started(op, {shim}({}));
                 }}",
                flat.join(", ")
            );
            uwriteln!(self.raw, "fn {shim}(args: u32) -> u32 = \"wit_{shim}\";");
        } else {
            if sig.retptr {
                flat.push("(int32_t)out".to_string());
            }
            let call = format!("{shim}({})", flat.join(", "));
            let body = match sig.results.first() {
                Some(ty) => {
                    let store = self.store(
                        resolve,
                        func.result.as_slice(),
                        "out",
                        vec!["r".to_string()],
                    );
                    format!("{} r = {call};\n{store}", Core::from(*ty).c_type())
                }
                None => format!("{call};"),
            };
            let free = |f: &str, v: &str| match f {
                "NULL" => String::new(),
                f => format!("{f}({v}, false);"),
            };
            uwriteln!(
                self.shims,
                "void wit_{shim}(uint8_t *args, uint8_t *out) {{
                     (void)out;
                     {prelude}
                     {body}
                     {}
                     rt_block_free(args);
                 }}
                 void wit_{shim}_free(uint8_t *out) {{ {} rt_block_free(out); }}",
                free(&free_args, "args"),
                free(&free_out, "out"),
            );
            uwriteln!(
                self.raw,
                "fn {shim}(args: u32, out: u32) = \"wit_{shim}\";
                 fn {shim}_free(out: u32) = \"wit_{shim}_free\";"
            );
        }
        shim
    }
}

/// The id that `Blood::drops` uses for an owned handle type.
fn resource_of(resolve: &Resolve, id: TypeId) -> TypeId {
    let id = dealias(resolve, id);
    match &resolve.types[id].kind {
        TypeDefKind::Handle(Handle::Own(id) | Handle::Borrow(id)) => dealias(resolve, *id),
        _ => id,
    }
}

fn import_module(resolve: &Resolve, key: Option<&WorldKey>, export: bool) -> String {
    let name = key.map_or("$root".to_string(), |key| resolve.name_world_key(key));
    match export {
        true => format!("[export]{name}"),
        false => name,
    }
}

fn indent(text: &str) -> String {
    text.lines().map(|line| format!("    {line}\n")).collect()
}

/// Generated Blood is built as plain strings, because `Source` reindents text
/// by its braces.
fn uwriteln_str(out: &mut String, text: &str) {
    out.push_str(text);
    out.push('\n');
}

/// Functions of a world's imports or exports, with the interface they are in.
fn functions<'a>(
    resolve: &'a Resolve,
    world: WorldId,
    export: bool,
) -> Vec<(Option<&'a WorldKey>, &'a Function)> {
    let world = &resolve.worlds[world];
    let items = if export {
        &world.exports
    } else {
        &world.imports
    };
    let mut out = Vec::new();
    for (key, item) in items {
        match item {
            WorldItem::Function(f) => out.push((None, f)),
            WorldItem::Interface { id, .. } => {
                let funcs = resolve.interfaces[*id].functions.values();
                out.extend(funcs.map(|f| (Some(key), f)));
            }
            WorldItem::Type { .. } => {}
        }
    }
    out
}

impl WorldGenerator for Blood {
    /// Names every type first, because bindings refer to each other across
    /// interfaces, and streams are named after their elements.
    fn preprocess(&mut self, resolve: &Resolve, world: WorldId) -> Result<()> {
        self.sizes.fill(resolve);
        for name in ["Rt", "Api", "Cancelled", "Op", "Io", "Cx"] {
            self.module("golem").reserve(name.to_string());
        }
        for export in [false, true] {
            let w = &resolve.worlds[world];
            let items = if export { &w.exports } else { &w.imports };
            for (key, item) in items {
                match item {
                    WorldItem::Interface { id, .. } => {
                        let namespace = self.namespace(resolve, key, export);
                        self.namespaces
                            .insert((key.clone(), export), namespace.clone());
                        for (name, ty) in &resolve.interfaces[*id].types {
                            self.name_type(resolve, &namespace, *ty);
                            if let TypeDefKind::Resource = resolve.types[*ty].kind {
                                if export {
                                    bail!(
                                        "exported resources are not supported by the Blood \
                                         generator yet: `{name}`"
                                    );
                                }
                                let module = import_module(resolve, Some(key), false);
                                self.resource_drop(&module, name, *ty);
                            }
                        }
                    }
                    WorldItem::Type { id, .. } => {
                        self.name_type(resolve, "world", *id);
                        if let TypeDefKind::Resource = resolve.types[*id].kind {
                            let name = resolve.types[*id].name.as_ref().unwrap();
                            self.resource_drop("$root", name, *id);
                        }
                    }
                    WorldItem::Function(_) => {}
                }
            }
        }
        let mut seen = HashMap::new();
        for export in [false, true] {
            for (key, func) in functions(resolve, world, export) {
                self.define_streams(resolve, key, func, export, &mut seen)?;
                let is_clock = key.is_some_and(|key| {
                    resolve
                        .name_world_key(key)
                        .starts_with("wasi:clocks/monotonic-clock@")
                });
                if !export && is_clock && func.name == "wait-for" && func.kind.is_async() {
                    self.clock = Some(import_module(resolve, key, false));
                }
            }
        }
        Ok(())
    }

    fn import_interface(
        &mut self,
        resolve: &Resolve,
        key: &WorldKey,
        id: InterfaceId,
        _files: &mut Files,
    ) -> Result<()> {
        let namespace = self.namespaces[&(key.clone(), false)].clone();
        for ty in resolve.interfaces[id].types.values() {
            self.define_type(resolve, &namespace, *ty)?;
        }
        for func in resolve.interfaces[id].functions.values() {
            self.import(resolve, Some(key), &namespace, func)?;
        }
        Ok(())
    }

    fn import_funcs(
        &mut self,
        resolve: &Resolve,
        _world: WorldId,
        funcs: &[(&str, &Function)],
        _files: &mut Files,
    ) {
        for (_, func) in funcs {
            if let Err(e) = self.import(resolve, None, "world", func) {
                self.exports.error.get_or_insert(e);
            }
        }
    }

    fn import_types(
        &mut self,
        resolve: &Resolve,
        _world: WorldId,
        types: &[(&str, TypeId)],
        _files: &mut Files,
    ) {
        for (_, ty) in types {
            if let Err(e) = self.define_type(resolve, "world", *ty) {
                self.exports.error.get_or_insert(e);
            }
        }
    }

    fn export_interface(
        &mut self,
        resolve: &Resolve,
        key: &WorldKey,
        id: InterfaceId,
        _files: &mut Files,
    ) -> Result<()> {
        let namespace = self.namespaces[&(key.clone(), true)].clone();
        for ty in resolve.interfaces[id].types.values() {
            self.define_type(resolve, &namespace, *ty)?;
        }
        for func in resolve.interfaces[id].functions.values() {
            self.export(resolve, Some(key), func)?;
        }
        Ok(())
    }

    fn export_funcs(
        &mut self,
        resolve: &Resolve,
        _world: WorldId,
        funcs: &[(&str, &Function)],
        _files: &mut Files,
    ) -> Result<()> {
        for (_, func) in funcs {
            self.export(resolve, None, func)?;
        }
        Ok(())
    }

    fn finish(&mut self, _resolve: &Resolve, _world: WorldId, files: &mut Files) -> Result<()> {
        if let Some(e) = self.exports.error.take() {
            return Err(e);
        }
        self.opts.async_.ensure_all_used()?;
        self.write_files(files)
    }
}

impl Blood {
    fn resource_drop(&mut self, module: &str, name: &str, id: TypeId) {
        let n = self.next();
        uwrite!(
            self.shims,
            "WASM_IMPORT(\"{module}\", \"[resource-drop]{name}\") extern void drop{n}_(uint32_t);
             void wit_drop{n}(uint32_t h) {{ drop{n}_(h); }}
             #define drop{n} wit_drop{n}
             "
        );
        uwriteln!(self.raw, "fn drop{n}(h: u32) = \"wit_drop{n}\";");
        self.drops.insert(id, format!("drop{n}"));
    }
}
