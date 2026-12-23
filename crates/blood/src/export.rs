//! Exported functions, and the layout of the generated files.
//!
//! An export calls a function that the user writes in the `user` namespace.
//! Blood traits cannot declare `needs`, so there is no interface type for it:
//! the generated call fails to compile when the user's function does not match.

use crate::abi::Core;
use crate::value::{at, case_name};
use crate::{Blood, Ret, ident, import_module, indent, uwriteln_str};
use anyhow::{Error, Result, bail};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use wit_bindgen_core::wit_parser::abi::AbiVariant;
use wit_bindgen_core::wit_parser::{
    Function, Handle, Mangling, Resolve, Type, TypeDefKind, TypeId, WorldKey,
};
use wit_bindgen_core::{Files, Source, dealias, uwriteln};

#[derive(Default)]
pub struct Exports {
    /// Blood entry points.
    src: String,
    /// Stub functions by namespace.
    stubs: BTreeMap<String, String>,
    /// Arms of `dispatch`, when the bindings are for a library.
    arms: String,
    /// The first error of a generator hook that cannot return one.
    pub error: Option<Error>,
}

impl Blood {
    pub fn export(
        &mut self,
        resolve: &Resolve,
        key: Option<&WorldKey>,
        func: &Function,
    ) -> Result<()> {
        let is_async = self.opts.async_.is_async(resolve, key, func, false);
        let n = self.next();
        let shim = format!("e{n}");
        self.export_shim(resolve, key, func, is_async, &shim);

        let types = match key {
            Some(key) => self.namespaces[&(key.clone(), true)].clone(),
            None => "world".to_string(),
        };
        let user_root = format!("{}user", self.root());
        let user = match types.strip_prefix(&format!("{}exports.", self.root())) {
            Some(path) => format!("{user_root}.{path}"),
            None => user_root.clone(),
        };
        let ret = self.ret(resolve, &types, func)?;
        let tys = func.params.iter().map(|p| p.ty).collect::<Vec<_>>();
        let (offsets, _) = self.block(&tys);
        let out_size = self.block(func.result.as_slice()).1;

        let mut values = self.values(resolve);
        let (mut lift, mut pass, mut params) = (String::new(), Vec::new(), Vec::new());
        let mut close = String::new();
        for (i, (param, offset)) in func.params.iter().zip(offsets).enumerate() {
            // A borrowed handle has to be given back before the result is
            // returned.
            if let Some(resource) = borrowed(resolve, &param.ty) {
                let name = &self.names[&resource];
                uwriteln_str(
                    &mut lift,
                    &format!(
                        "let a{i} = {name}.from_raw(golem.Rt.get_u32({}))",
                        at("args", offset)
                    ),
                );
                close.push_str(&format!("defer {name}.close(move a{i}); "));
                pass.push(format!("a{i}"));
                params.push(self.param(resolve, &self.var(&param.name), &param.ty)?);
                continue;
            }
            if values.has_borrow(&param.ty) {
                bail!(
                    "exported function `{}` takes a `borrow` inside another type, which is not \
                     supported by the Blood generator",
                    func.name
                );
            }
            let value = values.lift(&param.ty, "args", offset)?;
            // Blood does not infer a type from `.None` or `.Ok(..)`.
            let ty = values.ty(&param.ty)?;
            uwriteln_str(&mut lift, &format!("let a{i}: {ty} = {value}"));
            let mv = if values.is_linear(&param.ty) {
                "move "
            } else {
                ""
            };
            pass.push(format!("{mv}a{i}"));
            params.push(self.param(resolve, &self.var(&param.name), &param.ty)?);
        }

        let context = if is_async { "mut cx" } else { "mut state" };
        pass.insert(0, context.to_string());
        let call = format!("{user}.{}({})", ident(func.item_name()), pass.join(", "));
        let cancelled = if is_async { "golem.Cancelled" } else { "" };
        let (result, fails, call) = match &ret {
            Ret::None => (String::new(), cancelled.to_string(), call),
            Ret::Plain(ty) => (
                format!(" -> {}", values.ty(ty)?),
                cancelled.to_string(),
                call,
            ),
            Ret::Fails { ok, err, error } => {
                let ok_ty = values.unit(ok)?;
                let whole = values.ty(&func.result.unwrap())?;
                let mut arms = self.catch_arms(resolve, err, error);
                if is_async {
                    arms.insert(
                        0,
                        "golem.Cancelled { .. } => { fail golem.Cancelled {} }".to_string(),
                    );
                }
                let attempt = match ok {
                    Some(_) => format!("Result.Ok({call}?)"),
                    None => format!("{call}?; Result.Ok(())"),
                };
                (
                    match ok {
                        Some(_) => format!(" -> {ok_ty}"),
                        None => String::new(),
                    },
                    match is_async {
                        true => format!("golem.Cancelled, {error}"),
                        false => error.clone(),
                    },
                    format!(
                        "{{ let r: {whole} = try {{ {attempt} }} catch {{\n{}}}; {}r }}",
                        indent(&arms.join("\n")),
                        if values.is_linear(&func.result.unwrap()) {
                            "move "
                        } else {
                            ""
                        },
                    ),
                )
            }
        };
        // `Fails` has handled its failures above, the others only have
        // `Cancelled` left.
        let question = match (&ret, is_async) {
            (Ret::Fails { .. }, _) | (_, false) => "",
            _ => "?",
        };
        let call = match close.is_empty() {
            true => format!("{call}{question}"),
            false => format!("{{ {close}{call}{question} }}"),
        };
        let (run, lower, returned) = match &func.result {
            Some(ty) => {
                let lower = values.lower(ty, "out", 0, "r")?;
                let mv = if values.is_linear(ty) { "move " } else { "" };
                let drop = match mv {
                    "" => String::new(),
                    _ => values.close(ty, "r")?,
                };
                let ty = values.ty(ty)?;
                (
                    format!("let r: {ty} = {call}\n"),
                    format!("let out = golem.Rt.block({out_size})\n{lower}\n"),
                    Some((format!("{mv}r"), ty, drop)),
                )
            }
            None => (
                format!("{call}\n"),
                "let out = golem.Rt.block(0)\n".to_string(),
                None,
            ),
        };

        let needs = self.export_needs();
        let out = &mut self.exports.src;
        // Exported directly, or called by `dispatch`.
        let mut entry = |result: &str, body: &str| {
            let body = indent(body);
            match self.opts.library {
                None => uwriteln_str(
                    out,
                    &format!(
                        "@export(\"blood_{shim}\") pub fn {shim}(state: u64, args: u32){result} {{\n    \
                             provide {{ golem.Rt, golem.raw.Raw }} {{\n{}    }}\n}}\n",
                        indent(&body)
                    ),
                ),
                Some(_) => {
                    uwriteln_str(
                        out,
                        &format!("fn {shim}(state: u64, args: u32){result} {needs} {{\n{body}}}\n"),
                    );
                    let arm = match result {
                        "" => format!("{n} => {{ {shim}(state, args); 0 }}"),
                        _ => format!("{n} => {shim}(state, args)"),
                    };
                    uwriteln_str(&mut self.exports.arms, &arm);
                }
            }
        };
        if is_async {
            entry(
                "",
                &format!(
                    "let cx = golem.Cx.new<{user_root}.State>(state)\n\
                     try {{ {shim}_run(mut cx, args)? }} catch {{ golem.Cancelled {{ .. }} => () }}\n\
                     golem.Cx.end(move cx)"
                ),
            );
            // The user's function can return early and go on, for example to
            // write to a stream that is part of the result.
            let early = format!(
                "return_{}",
                format!("{user}.{}", func.item_name())
                    .trim_start_matches(&format!("{user_root}."))
                    .replace("r#", "")
                    .replace(['.', '-'], "_")
            );
            let (pass, param, drop) = match returned {
                Some((pass, ty, drop)) => {
                    let mv = pass.strip_suffix('r').unwrap();
                    (pass.clone(), format!("{mv}r: {ty}"), drop)
                }
                None => Default::default(),
            };
            uwriteln_str(
                out,
                &format!(
                    "fn {shim}_run(mut cx: golem.Cx<{user_root}.State>, args: u32) {needs} fails {{ golem.Cancelled }} {{\n\
                     {}    golem.raw.Raw.{shim}_free(args)\n\
                     {}    if golem.Rt.has_returned() != 0 {{ {drop} }} else {{ {early}({pass}) }}\n}}\n",
                    indent(&lift),
                    indent(&run),
                ),
            );
            uwriteln_str(
                out,
                &format!(
                    "/// Returns from `{user}.{}` while it goes on. Its own result is then dropped.\n\
                     pub fn {early}({param}) needs {{ golem.Api }} {{\n\
                     {}    golem.raw.Raw.{shim}_return(out)\n}}\n",
                    ident(func.item_name()),
                    indent(&lower),
                ),
            );
            uwriteln!(
                self.raw,
                "fn {shim}_free(args: u32) = \"wit_{shim}_free\";
                 fn {shim}_return(out: u32) = \"wit_{shim}_return\";"
            );
        } else {
            entry(
                " -> u32",
                &format!(
                    "let s = std.hot.box_take<{user_root}.State>(state)\n\
                     defer std.hot.box_put(state, move s)\n\
                     {shim}_run(mut s, args)"
                ),
            );
            uwriteln_str(
                out,
                &format!(
                    "fn {shim}_run(mut state: {user_root}.State, args: u32) -> u32 {needs} {{\n\
                     {}    golem.raw.Raw.{shim}_free(args)\n\
                     {}    out\n}}\n",
                    indent(&lift),
                    indent(&format!("{run}{lower}")),
                ),
            );
            uwriteln!(self.raw, "fn {shim}_free(args: u32) = \"wit_{shim}_free\";");
        }

        if self.opts.generate_stubs {
            params.insert(
                0,
                match is_async {
                    true => format!("mut cx: golem.Cx<{user_root}.State>"),
                    false => format!("mut state: {user_root}.State"),
                },
            );
            let fails = match &fails[..] {
                "" => String::new(),
                fails => format!(" fails {{ {fails} }}"),
            };
            // Calling itself gives the body the right type, whatever it is. The
            // full path is needed when a parameter has the function's name.
            let name = ident(func.item_name());
            let mut again = vec![context.to_string()];
            for param in &func.params {
                let mv = if self.values(resolve).is_linear(&param.ty) {
                    "move "
                } else {
                    ""
                };
                again.push(format!("{mv}{}", self.var(&param.name)));
            }
            let question = if fails.is_empty() { "" } else { "?" };
            let stub = format!(
                "pub fn {name}({}){result} {needs}{fails} {{\n    \
                     golem.trap() // not implemented\n    \
                     {user}.{name}({}){question}\n}}\n",
                params.join(", "),
                again.join(", "),
            );
            self.exports.stubs.entry(user).or_default().push_str(&stub);
        }
        Ok(())
    }

    /// The `needs` clause of everything that runs the user's functions.
    fn export_needs(&self) -> String {
        match &self.opts.library {
            Some(service) => format!("needs {{ golem.Api, {service} }}"),
            None => "needs { golem.Api }".to_string(),
        }
    }

    /// Arms that turn every failure of type `error` into `Result.Err`.
    fn catch_arms(&self, resolve: &Resolve, err: &Option<Type>, error: &str) -> Vec<String> {
        let named = match err {
            Some(Type::Id(id)) => {
                let id = dealias(resolve, *id);
                self.names
                    .contains_key(&id)
                    .then(|| &resolve.types[id].kind)
            }
            _ => None,
        };
        let fields = |names: Vec<String>| {
            let names = names.join(", ");
            format!("{error} {{ {names} }} => Result.Err({error} {{ {names} }})")
        };
        match named {
            Some(TypeDefKind::Enum(e)) => e
                .cases
                .iter()
                .map(|c| {
                    let case = format!("{error}.{}", case_name(&c.name));
                    format!("{case} => Result.Err({case})")
                })
                .collect(),
            Some(TypeDefKind::Variant(v)) => v
                .cases
                .iter()
                .map(|c| {
                    let payload = if c.ty.is_some() { "(x)" } else { "" };
                    let case = format!("{error}.{}{payload}", case_name(&c.name));
                    format!("{case} => Result.Err({case})")
                })
                .collect(),
            Some(TypeDefKind::Record(r)) => {
                vec![fields(r.fields.iter().map(|f| ident(&f.name)).collect())]
            }
            Some(TypeDefKind::Flags(_)) => vec![fields(vec!["bits".to_string()])],
            Some(_) => unreachable!("other named types are not errors"),
            None => vec![match err {
                Some(Type::String) => format!("{error} {{ message }} => Result.Err(message)"),
                Some(_) => format!("{error} {{ value }} => Result.Err(value)"),
                None => format!("{error} {{ .. }} => Result.Err(())"),
            }],
        }
    }

    fn export_shim(
        &mut self,
        resolve: &Resolve,
        key: Option<&WorldKey>,
        func: &Function,
        is_async: bool,
        shim: &str,
    ) {
        let (variant, prefix) = match is_async {
            true => (AbiVariant::GuestExportAsync, "[async-lift]"),
            false => (AbiVariant::GuestExport, ""),
        };
        let sig = resolve.wasm_signature(variant, func);
        let interface = key.map(|key| resolve.name_world_key(key));
        let export = func.legacy_core_export_name(interface.as_deref());
        let tys = func.params.iter().map(|p| p.ty).collect::<Vec<_>>();
        let args_size = self.block(&tys).1;
        let c_params = sig.params.iter().enumerate();
        let c_params = c_params
            .map(|(i, ty)| format!("{} a{i}", Core::from(*ty).c_type()))
            .collect::<Vec<_>>()
            .join(", ");
        let c_params = if c_params.is_empty() {
            "void".to_string()
        } else {
            c_params
        };
        // Too many parameters arrive as a block from `cabi_realloc`, which is
        // exactly what a block of arguments is.
        let store = match sig.indirect_params {
            true => "uint8_t *args = (uint8_t *)a0;\n".to_string(),
            false => {
                let flat = (0..sig.params.len()).map(|i| format!("a{i}")).collect();
                format!(
                    "uint8_t *args = rt_block({args_size});\n{}",
                    self.store(resolve, &tys, "args", flat)
                )
            }
        };
        let free_args = self.free_fn(resolve, &format!("{shim}_free_args"), &tys);
        let free_out = self.free_fn(resolve, &format!("{shim}_free_out"), func.result.as_slice());
        let free = |f: &str, v: &str| match f {
            "NULL" => String::new(),
            f => format!("{f}({v}, false);"),
        };
        // The Blood side has copied the arguments and taken their handles.
        uwriteln!(
            self.shims,
            "\nvoid wit_{shim}_free(uint8_t *args) {{ {} rt_block_free(args); }}",
            free(&free_args, "args")
        );
        let release = format!("{} rt_block_free(out);", free(&free_out, "out"));
        let n = &shim[1..];
        match (&self.opts.library, is_async) {
            (None, true) => uwriteln!(
                self.shims,
                "extern void blood_{shim}(uint64_t state, uint8_t *args);"
            ),
            (None, false) => uwriteln!(
                self.shims,
                "extern uint8_t *blood_{shim}(uint64_t state, uint8_t *args);"
            ),
            (Some(_), true) => uwriteln!(
                self.shims,
                "static void blood_{shim}(uint64_t state, uint8_t *args) {{ blood_dispatch({n}, state, args); }}"
            ),
            (Some(_), false) => uwriteln!(
                self.shims,
                "static uint8_t *blood_{shim}(uint64_t state, uint8_t *args) {{ return blood_dispatch({n}, state, args); }}"
            ),
        }
        if is_async {
            let (module, name, ret_sig) = func.task_return_import(resolve, key, Mangling::Legacy);
            debug_assert_eq!(module, import_module(resolve, key, true));
            let (prelude, flat) = match ret_sig.indirect_params {
                true => (String::new(), vec!["(int32_t)out".to_string()]),
                false => self.load(resolve, func.result.as_slice(), "out"),
            };
            let ret_params = ret_sig.params.iter().map(|ty| Core::from(*ty).c_type());
            let ret_params = ret_params.collect::<Vec<_>>().join(", ");
            let ret_params = if ret_params.is_empty() {
                "void"
            } else {
                &ret_params
            };
            uwriteln!(
                self.shims,
                "WASM_IMPORT(\"{module}\", \"{name}\") extern void {shim}_task_return({ret_params});
                 void wit_{shim}_return(uint8_t *out) {{
                     {prelude}
                     rt_returned();
                     {shim}_task_return({});
                     {release}
                 }}
                 WASM_EXPORT(\"{prefix}{export}\") int32_t {shim}({c_params}) {{
                     {store}
                     return rt_spawn(blood_{shim}, agent_state(), args);
                 }}
                 WASM_EXPORT(\"[callback]{prefix}{export}\") int32_t {shim}_callback(uint32_t event, uint32_t waitable, uint32_t code) {{
                     return rt_callback(event, waitable, code);
                 }}",
                flat.join(", ")
            );
            return;
        }
        let c_result = match sig.results.first() {
            Some(ty) => Core::from(*ty).c_type(),
            None => "void",
        };
        let finish = if sig.retptr {
            "return (int32_t)out;".to_string()
        } else if sig.results.is_empty() {
            release.clone()
        } else {
            let (prelude, flat) = self.load(resolve, func.result.as_slice(), "out");
            format!(
                "{prelude}\n{c_result} r = {};\n{release}\nreturn r;",
                flat[0]
            )
        };
        uwriteln!(
            self.shims,
            "WASM_EXPORT(\"{export}\") {c_result} {shim}({c_params}) {{
                 {store}
                 void *task = rt_sync_enter();
                 uint8_t *out = blood_{shim}(agent_state(), args);
                 rt_sync_exit(task);
                 {finish}
             }}"
        );
        if sig.retptr {
            uwriteln!(
                self.shims,
                "WASM_EXPORT(\"cabi_post_{export}\") void {shim}_post(uint8_t *out) {{ {release} }}"
            );
        }
    }

    pub fn write_files(&mut self, files: &mut Files) -> Result<()> {
        let version = env!("CARGO_PKG_VERSION");
        let header = format!("// Generated by `wit-bindgen` {version}. DO NOT EDIT!\n");
        let has_exports = !self.exports.src.is_empty();

        // Lines between `//#clock` and `//#end` need a clock to import.
        let mut runtime = String::new();
        let mut skip = false;
        for line in include_str!("runtime/golem.blood").lines() {
            match line {
                "//#clock" => skip = self.clock.is_none(),
                "//#end" => skip = false,
                line if !skip => uwriteln_str(&mut runtime, line),
                _ => {}
            }
        }
        runtime.push_str(
            "\n/// Everything that generated functions need.\n\
             pub bundle Api = { Rt, golem.raw.Raw }\n\n",
        );
        for (namespace, module) in &self.modules {
            let src = &module.src;
            let contents = match &namespace[..] {
                "golem" => format!("{header}{runtime}{src}"),
                _ if src.is_empty() => continue,
                _ => format!("{header}namespace {namespace};\n\n{src}"),
            };
            files.push(&source_path(namespace), contents.as_bytes());
        }
        let raw = format!(
            "{header}namespace golem.raw;\nshareable extern service Raw {{\n{}    fn unused() = \"wit_unused\";\n}}\n",
            indent(&self.raw)
        );
        files.push("src/golem/raw.blood", raw.as_bytes());
        if has_exports {
            let export = match self.opts.library {
                Some(_) => "",
                None => "@export(\"blood_state\") ",
            };
            let user_root = format!("{}user", self.root());
            let mut entry = format!(
                "{header}namespace golem.entry;\n\n\
                 // The state may hold handles, which cannot just be dropped.\n\
                 fn no_memory(move s: {user_root}.State) -> u64 {{ golem.trap(); no_memory(move s) }}\n\
                 {export}pub fn state() -> u64 {{\n    \
                     match std.hot.try_box_new<{user_root}.State>({user_root}.State.init()) {{ .Ok(h) => h, .Err(s) => no_memory(move s) }}\n}}\n\n{}",
                self.exports.src
            );
            if self.opts.library.is_some() {
                // Export 0 creates the state and writes its handle to `args`.
                uwriteln_str(
                    &mut entry,
                    &format!(
                        "/// Runs one export. The application exports this as `blood_dispatch`.\n\
                         pub fn dispatch(export: u32, state: u64, args: u32) -> u32 {} {{\n    match export {{\n        \
                             0 => {{ golem.Rt.set_u64(args, golem.entry.state()); 0 }}\n{}        \
                             _ => {{ golem.trap(); 0 }}\n    }}\n}}",
                        self.export_needs(),
                        indent(&indent(&self.exports.arms)),
                    ),
                );
            }
            files.push("src/golem/entry.blood", entry.as_bytes());
        }

        let mut shims =
            format!("{header}#ifdef __wasm__\n#include \"rt.h\"\n\nvoid wit_unused(void) {{}}\n");
        if has_exports {
            shims.push_str(match self.opts.library {
                None => "extern uint64_t blood_state(void);\n",
                Some(_) => {
                    "extern uint8_t *blood_dispatch(uint32_t export, uint64_t state, uint8_t *args);\n\
                     static uint64_t blood_state(void) { uint64_t h; blood_dispatch(0, 0, (uint8_t *)&h); return h; }\n"
                }
            });
            shims.push_str(
                "static uint64_t agent_state(void) {\n  \
                   static uint64_t state;\n  \
                   if (!state) state = blood_state();\n  \
                   return state;\n}\n\n",
            );
        }
        shims.push_str(&self.shims);
        // Indents the C. `Source` has to see whole lines to match braces.
        let mut indented = Source::default();
        indented.push_str(&shims);
        // Native programs, such as unit tests, can link the calls but not make them.
        indented.push_str("#else\nextern void rt_no_host(void);\nvoid wit_unused(void) {}\n");
        for line in self.raw.lines() {
            if let Some((_, name)) = line.trim_end_matches("\";").rsplit_once(" = \"") {
                uwriteln!(indented, "void {name}(void) {{ rt_no_host(); }}");
            }
        }
        indented.push_str("#endif // __wasm__\n");
        files.push("c/shims.c", indented.as_bytes());
        let config = match &self.clock {
            Some(module) => format!("{header}#define RT_CLOCK_MODULE \"{module}\"\n"),
            None => header.clone(),
        };
        files.push("c/rt_config.h", config.as_bytes());
        files.push("c/rt.c", include_bytes!("runtime/rt.c"));
        files.push("c/rt.h", include_bytes!("runtime/rt.h"));
        files.push("c/libc/stdlib.h", include_bytes!("runtime/libc/stdlib.h"));
        files.push("c/libc/string.h", include_bytes!("runtime/libc/string.h"));

        if self.opts.generate_stubs {
            files.push("package.blood", include_bytes!("runtime/package.blood"));
            if has_exports {
                let state = "pub struct State {}\npub fn State.init() -> State { State {} }\n";
                let root = self.exports.stubs.entry("user".to_string()).or_default();
                root.insert_str(0, state);
                for (namespace, src) in &self.exports.stubs {
                    let contents = format!("namespace {namespace};\n\n{src}");
                    files.push(&source_path(namespace), contents.as_bytes());
                }
            }
        }
        Ok(())
    }
}

/// The resource of a parameter that is a borrowed handle.
fn borrowed(resolve: &Resolve, ty: &Type) -> Option<TypeId> {
    let Type::Id(id) = ty else { return None };
    match resolve.types[dealias(resolve, *id)].kind {
        TypeDefKind::Handle(Handle::Borrow(id)) => Some(dealias(resolve, id)),
        _ => None,
    }
}

/// Blood takes the namespace from the file's contents, but goes by its path to
/// recognize tests, which it silently leaves out of builds.
fn source_path(namespace: &str) -> String {
    let mut path = "src".to_string();
    for segment in namespace.replace("r#", "").split('.') {
        path.push('/');
        path.push_str(segment);
        let skipped = ["_test", "_tests", "_spec"];
        if segment == "tests" || skipped.iter().any(|end| segment.ends_with(end)) {
            path.push('_');
        }
    }
    path + ".blood"
}
