//! Attribute macros for tourbillon (DESIGN section 10).
//!
//! Generated code references the runtime crate through absolute
//! `::tourbillon` paths: a rename of the `tourbillon` dependency is not
//! supported (documented limitation).
//!
//! Group composition follows divan's pattern: `#[bench_group]` registers a
//! group under the module path where it is applied, and `#[bench]` records
//! `module_path!()`; the runtime composes group paths by module-path
//! prefix matching, so nested groups accumulate without rewriting nested
//! attributes.

use std::collections::HashSet;

use proc_macro::TokenStream;
use proc_macro2::{Span, TokenStream as TokenStream2, TokenTree};
use quote::{ToTokens, format_ident, quote};
use syn::{
    Expr, ExprLit, FnArg, ItemFn, ItemMod, Lit, LitStr, Meta, Type, parse::Parser, parse_quote,
    punctuated::Punctuated, token::Comma,
};

/// Register a function as a benchmark.
///
/// Options:
/// - `name = "x"`: bench name (default: the fn name)
/// - `tags = ["a", "b"]`: listed by `--list`, carried in the JSON run document, and matched by
///   `tag:` patterns (filter, `--skip`, `--rerun`)
/// - `bytes = <u64 expr>`: IEC bytes processed per iteration (B/s, KiB/s, MiB/s, ...) for
///   throughput reporting
/// - `bytes_decimal = <u64 expr>`: SI bytes processed per iteration (B/s, KB/s, MB/s, ...)
/// - `bits = <u64 expr>`: SI bits processed per iteration (b/s, Kb/s, Mb/s, ...)
/// - `elements = <u64 expr>`: SI elements processed per iteration (elem/s, Kelem/s, ...)
/// - `args = [expr, ...]`: one entry per value; each call receives the value as its sole argument,
///   entry ids get a `/expr` suffix. Values are built once (lazily, on first use) and cloned per
///   execution, so the value type must be `Clone + 'static`. The per-execution clone runs inside
///   the timing loop, and each entry carries a clone probe, so the run reports the clone's share of
///   the per-iteration estimate like `bench_with_setup_mut` does
/// - `types = [T, ...]`: generic monomorphization, one entry per type, id suffix `/T`; the generic
///   fn takes no runtime parameters, so values it needs are created inside its body (e.g.
///   `T::default()`)
/// - `min_samples = <n>`: floor on collected samples before the sequential precision rule may stop
///   the sampling loop. A multimodal body (bimodal channels, allocator warm-up) otherwise stops on
///   whichever mode the first draws land in, reporting a misleadingly tight CI; the floor keeps the
///   loop sampling toward the other modes at the cost of wall time on every well-behaved run, so
///   raising it above the CLI default is the author's opt-in. The floor only raises the effective
///   floor — `min_samples = 0` leaves it at the CLI's value, so disabling entirely is the CLI's
///   `--min-samples 0`. Combines with the CLI `--min-samples` floor by maximum and rides the binary
///   fingerprint: changing it re-measures, without config-hash churn. The cap is not floored — the
///   loop still exits `imprecise` when the budget runs out under the floor
///
/// A throughput expression may reference the parameter of an `args` bench (`bytes = 4 * n`) or
/// the type parameter of a `types` bench (`bytes = size_of::<T>() as u64`): it is evaluated per
/// entry, at most once per process on the entry's first use, against the same lazily built value /
/// concrete type the entry runs with.
///
/// `args` and `types` are mutually exclusive; the four throughput options are mutually
/// exclusive.
#[proc_macro_attribute]
pub fn bench(attr: TokenStream, item: TokenStream) -> TokenStream {
    expand_bench(attr.into(), item.into())
        .map_or_else(|err| err.to_compile_error().into(), Into::into)
}

/// Attach a group name (and tags, and throughput) to all benchmarks
/// inside a module. Nested `bench_group` modules
/// compose. A group-level throughput option applies to every bench in
/// the group that does not declare its own; the innermost group wins
/// among nested groups.
#[proc_macro_attribute]
pub fn bench_group(attr: TokenStream, item: TokenStream) -> TokenStream {
    expand_bench_group(attr.into(), item.into())
        .map_or_else(|err| err.to_compile_error().into(), Into::into)
}

/// Generate the bench binary entry point (`fn main() { tourbillon::main() }`)
/// for a `fn main()` stub in a bench target.
#[proc_macro_attribute]
pub fn main(attr: TokenStream, item: TokenStream) -> TokenStream {
    expand_main(attr.into(), item.into())
        .map_or_else(|err| err.to_compile_error().into(), Into::into)
}

/// Parsed `#[bench]` / `#[bench_group]` throughput option.
enum ThroughputOption {
    Bytes(Expr),
    BytesDecimal(Expr),
    Bits(Expr),
    Elements(Expr),
}

impl ThroughputOption {
    fn expr(&self) -> &Expr {
        match self {
            Self::Bytes(expr)
            | Self::BytesDecimal(expr)
            | Self::Bits(expr)
            | Self::Elements(expr) => expr,
        }
    }

    /// `Throughput` variant constructing this unit, as an ident.
    fn variant(&self) -> proc_macro2::Ident {
        let name = match self {
            Self::Bytes(_) => "Bytes",
            Self::BytesDecimal(_) => "BytesDecimal",
            Self::Bits(_) => "Bits",
            Self::Elements(_) => "Elements",
        };
        proc_macro2::Ident::new(name, Span::call_site())
    }
}

/// All throughput option keys, for shared parsing, exclusivity errors,
/// and unknown-option messages.
const THROUGHPUT_KEYS: [&str; 4] = ["bytes", "bytes_decimal", "bits", "elements"];

/// Parse one throughput option from a `key = value` meta.
fn parse_throughput(meta: &Meta, nv: &syn::MetaNameValue) -> syn::Result<ThroughputOption> {
    let key = nv
        .path
        .get_ident()
        .map(ToString::to_string)
        .unwrap_or_default();
    match key.as_str() {
        "bytes" => Ok(ThroughputOption::Bytes(nv.value.clone())),
        "bytes_decimal" => Ok(ThroughputOption::BytesDecimal(nv.value.clone())),
        "bits" => Ok(ThroughputOption::Bits(nv.value.clone())),
        "elements" => Ok(ThroughputOption::Elements(nv.value.clone())),
        _ => Err(syn::Error::new_spanned(
            meta,
            format!(
                "unknown throughput option; expected one of `{}`",
                THROUGHPUT_KEYS.join("`, `")
            ),
        )),
    }
}

/// Parsed `#[bench]` options.
struct BenchOptions {
    name: Option<LitStr>,
    tags: Vec<LitStr>,
    args: Option<Vec<Expr>>,
    types: Option<Vec<Type>>,
    throughput: Option<ThroughputOption>,
    min_samples: Option<usize>,
}

/// Parsed `#[bench_group]` options.
struct GroupOptions {
    name: Option<LitStr>,
    tags: Vec<LitStr>,
    throughput: Option<ThroughputOption>,
}

impl BenchOptions {
    fn parse(attr: TokenStream2) -> syn::Result<Self> {
        // `attr` is reused for the args/types exclusivity error span.
        let metas = Punctuated::<Meta, Comma>::parse_terminated.parse2(attr.clone())?;
        let mut options = Self {
            name: None,
            tags: Vec::new(),
            args: None,
            types: None,
            throughput: None,
            min_samples: None,
        };
        for meta in metas {
            let Meta::NameValue(nv) = &meta else {
                return Err(syn::Error::new_spanned(
                    meta,
                    "bench options take the `key = value` form",
                ));
            };
            let option = nv
                .path
                .get_ident()
                .map(ToString::to_string)
                .unwrap_or_default();
            match option.as_str() {
                "name" => {
                    if options.name.is_some() {
                        return Err(syn::Error::new_spanned(
                            meta,
                            "`name` is specified more than once",
                        ));
                    }
                    options.name = Some(expect_str_lit(&nv.value, "name")?);
                },
                "tags" => {
                    for elem in array_elems(&nv.value, "tags")? {
                        options.tags.push(expect_str_lit(elem, "tags")?);
                    }
                },
                "args" => {
                    if options.args.is_some() {
                        return Err(syn::Error::new_spanned(
                            meta,
                            "`args` is specified more than once",
                        ));
                    }
                    options.args = Some(array_elems(&nv.value, "args")?.iter().cloned().collect());
                },
                "types" => {
                    if options.types.is_some() {
                        return Err(syn::Error::new_spanned(
                            meta,
                            "`types` is specified more than once",
                        ));
                    }
                    let elems = array_elems(&nv.value, "types")?;
                    let mut types = Vec::with_capacity(elems.len());
                    for elem in elems {
                        types.push(syn::parse2(elem.to_token_stream()).map_err(|err| {
                            syn::Error::new_spanned(
                                elem,
                                format!("`types` expects a list of types: {err}"),
                            )
                        })?);
                    }
                    options.types = Some(types);
                },
                "bytes" | "bytes_decimal" | "bits" | "elements" => {
                    if options.throughput.is_some() {
                        return Err(syn::Error::new_spanned(
                            meta,
                            "throughput options are mutually exclusive and may only be specified \
                             once",
                        ));
                    }
                    options.throughput = Some(parse_throughput(&meta, nv)?);
                },
                "min_samples" => {
                    if options.min_samples.is_some() {
                        return Err(syn::Error::new_spanned(
                            meta,
                            "`min_samples` is specified more than once",
                        ));
                    }
                    options.min_samples = Some(expect_int_lit(&nv.value, "min_samples")?);
                },
                _ => {
                    return Err(syn::Error::new_spanned(
                        meta,
                        "unknown bench option; expected `name`, `tags`, `args`, `types`, \
                         `min_samples`, or a throughput option",
                    ));
                },
            }
        }
        if options.args.is_some() && options.types.is_some() {
            return Err(syn::Error::new_spanned(
                attr,
                "`args` and `types` are mutually exclusive",
            ));
        }
        Ok(options)
    }
}

impl GroupOptions {
    fn parse(attr: TokenStream2) -> syn::Result<Self> {
        let metas = Punctuated::<Meta, Comma>::parse_terminated.parse2(attr)?;
        let mut options = Self {
            name: None,
            tags: Vec::new(),
            throughput: None,
        };
        for meta in metas {
            let Meta::NameValue(nv) = &meta else {
                return Err(syn::Error::new_spanned(
                    meta,
                    "bench_group options take the `key = value` form",
                ));
            };
            if nv.path.is_ident("name") {
                if options.name.is_some() {
                    return Err(syn::Error::new_spanned(
                        meta,
                        "`name` is specified more than once",
                    ));
                }
                options.name = Some(expect_str_lit(&nv.value, "name")?);
            } else if nv.path.is_ident("tags") {
                for elem in array_elems(&nv.value, "tags")? {
                    options.tags.push(expect_str_lit(elem, "tags")?);
                }
            } else if THROUGHPUT_KEYS.iter().any(|key| nv.path.is_ident(*key)) {
                if options.throughput.is_some() {
                    return Err(syn::Error::new_spanned(
                        meta,
                        "throughput options are mutually exclusive and may only be specified once",
                    ));
                }
                options.throughput = Some(parse_throughput(&meta, nv)?);
            } else {
                return Err(syn::Error::new_spanned(
                    meta,
                    "unknown bench_group option; expected `name`, `tags`, or a throughput option",
                ));
            }
        }
        Ok(options)
    }
}

/// Elements of an array-valued option (`tags = [...]`, `args = [...]`).
fn array_elems<'a>(value: &'a Expr, option: &str) -> syn::Result<&'a Punctuated<Expr, Comma>> {
    if let Expr::Array(array) = value {
        Ok(&array.elems)
    } else {
        Err(syn::Error::new_spanned(
            value,
            format!("`{option}` expects an array literal, like `{option} = [a, b]`"),
        ))
    }
}

/// Extract a string literal from a `name = ...` value.
fn expect_str_lit(expr: &Expr, option: &str) -> syn::Result<LitStr> {
    if let Expr::Lit(ExprLit {
        lit: Lit::Str(lit), ..
    }) = expr
    {
        Ok(lit.clone())
    } else {
        Err(syn::Error::new_spanned(
            expr,
            format!("`{option}` expects a string literal"),
        ))
    }
}

/// Extract a non-negative integer literal from an option value.
fn expect_int_lit(expr: &Expr, option: &str) -> syn::Result<usize> {
    if let Expr::Lit(ExprLit {
        lit: Lit::Int(lit), ..
    }) = expr
    {
        lit.base10_parse().map_err(|err| {
            syn::Error::new_spanned(
                lit,
                format!("`{option}` expects a non-negative integer literal: {err}"),
            )
        })
    } else {
        Err(syn::Error::new_spanned(
            expr,
            format!("`{option}` expects a non-negative integer literal"),
        ))
    }
}

/// An ident rendered as a name: raw-identifier prefixes are stripped.
fn ident_name(ident: &proc_macro2::Ident) -> String {
    let name = ident.to_string();
    name.strip_prefix("r#").unwrap_or(&name).to_owned()
}

/// A type rendered compactly for id suffixes (`Vec<u8>`, not `Vec < u8 >`).
fn type_name(ty: &Type) -> String {
    ty.to_token_stream().to_string().replace(' ', "")
}

/// An `args` value rendered as an id suffix: tokens joined without
/// whitespace, descending into groups, so `1 + 1` renders `1+1` and
/// `Point { x: 1 }` renders `Point{x:1}` instead of the spaced-out
/// token-stream display. A string literal is one token rendered as
/// written, so its inner spaces survive.
fn arg_id_suffix(expr: &Expr) -> String {
    fn compact(tokens: TokenStream2) -> String {
        tokens
            .into_iter()
            .map(|tt| match tt {
                TokenTree::Group(group) => {
                    let (open, close) = match group.delimiter() {
                        proc_macro2::Delimiter::Parenthesis => ("(", ")"),
                        proc_macro2::Delimiter::Bracket => ("[", "]"),
                        proc_macro2::Delimiter::Brace => ("{", "}"),
                        proc_macro2::Delimiter::None => ("", ""),
                    };
                    format!("{open}{}{close}", compact(group.stream()))
                },
                other => other.to_string(),
            })
            .collect()
    }
    compact(expr.to_token_stream())
}

/// Reject duplicate `args` values that would share one bench id: the
/// entries would overwrite each other's results under a name that
/// looks unique to the user.
fn reject_duplicate_args(exprs: &[Expr], base_name: &str) -> syn::Result<()> {
    let mut seen: HashSet<String> = HashSet::with_capacity(exprs.len());
    for expr in exprs {
        let suffix = arg_id_suffix(expr);
        if !seen.insert(suffix.clone()) {
            return Err(syn::Error::new_spanned(
                expr,
                format!(
                    "duplicate `args` value: two entries would share the bench id \
                     `{base_name}/{suffix}`"
                ),
            ));
        }
    }
    Ok(())
}

/// Reject duplicate `types` instantiations that would share one bench
/// id, for the same reason as [`reject_duplicate_args`].
fn reject_duplicate_types(types: &[Type], base_name: &str) -> syn::Result<()> {
    let mut seen: HashSet<String> = HashSet::with_capacity(types.len());
    for ty in types {
        let suffix = type_name(ty);
        if !seen.insert(suffix.clone()) {
            return Err(syn::Error::new_spanned(
                ty,
                format!(
                    "duplicate `types` entry: two entries would share the bench id \
                     `{base_name}/{suffix}`"
                ),
            ));
        }
    }
    Ok(())
}

/// `&[#("a"),*]` or `&[]` for a raw entry's tag list.
fn tags_expr(tags: &[LitStr]) -> TokenStream2 {
    if tags.is_empty() { quote!(&[]) } else { quote!(&[#(#tags),*]) }
}

/// One registry entry to generate: its id, entry fn name, entry fn code,
/// its clone-probe fn item, and its throughput thunk fn item.
struct BenchEntry {
    id: String,
    name: proc_macro2::Ident,
    code: TokenStream2,
    /// Clone-probe fn item for `args` entries: one call builds a body
    /// that joins the lazily built value and performs exactly one clone
    /// (and drop) of it per call, mirroring the timed entry fn's
    /// per-execution clone, so the runtime can report the clone's share
    /// of the per-iteration estimate. `None` on `types`/plain entries,
    /// which clone nothing per execution.
    probe: Option<TokenStream2>,
    /// Throughput thunk: `fn() -> ::tourbillon::Throughput`, evaluated by
    /// the dispatch layer at most once per process per entry, when the
    /// entry is first used. `None` when the bench declares no
    /// throughput; `args`/`types` benches bind or monomorphize their
    /// declared expression per entry, so one thunk exists per entry.
    tp_thunk: Option<TokenStream2>,
}

/// Whether `tokens` mention `ident` as a bare identifier, descending
/// into delimiter groups.
fn mentions_ident(tokens: &TokenStream2, ident: &str) -> bool {
    for tt in tokens.clone() {
        match tt {
            TokenTree::Ident(found) if found == ident => return true,
            TokenTree::Group(group) if mentions_ident(&group.stream(), ident) => return true,
            _ => {},
        }
    }
    false
}

/// Identifiers a parameter pattern binds: a simple `n` binds `n`,
/// destructuring patterns bind their fields.
fn pattern_idents(pat: &syn::Pat) -> Vec<String> {
    fn collect(pat: &syn::Pat, out: &mut Vec<String>) {
        use syn::Pat;
        match pat {
            Pat::Ident(pi) => out.push(pi.ident.to_string()),
            Pat::Struct(p) => p.fields.iter().for_each(|f| collect(&f.pat, out)),
            Pat::TupleStruct(p) => p.elems.iter().for_each(|e| collect(e, out)),
            Pat::Tuple(p) => p.elems.iter().for_each(|e| collect(e, out)),
            Pat::Slice(p) => p.elems.iter().for_each(|e| collect(e, out)),
            Pat::Reference(p) => collect(&p.pat, out),
            Pat::Paren(p) => collect(&p.pat, out),
            Pat::Type(p) => collect(&p.pat, out),
            Pat::Or(p) => p.cases.iter().for_each(|c| collect(c, out)),
            _ => {},
        }
    }
    let mut out = Vec::new();
    collect(pat, &mut out);
    out
}

/// `tokens` with every bare `ident` replaced by `replacement`, descending
/// into delimiter groups.
fn substitute_ident(tokens: TokenStream2, ident: &str, replacement: &TokenStream2) -> TokenStream2 {
    tokens
        .into_iter()
        .map(|tt| match tt {
            TokenTree::Ident(found) if found == ident => replacement.clone(),
            TokenTree::Group(group) => TokenTree::Group(proc_macro2::Group::new(
                group.delimiter(),
                substitute_ident(group.stream(), ident, replacement),
            ))
            .into(),
            other => TokenStream2::from(other),
        })
        .collect()
}

/// Thunk fn item evaluating one entry's throughput, deferred past
/// registry composition (the dispatch layer runs it at most once per
/// process).
fn throughput_thunk(name: &proc_macro2::Ident, body: &TokenStream2) -> TokenStream2 {
    quote! {
        fn #name() -> ::tourbillon::Throughput {
            #body
        }
    }
}

fn expand_bench(attr: TokenStream2, item: TokenStream2) -> syn::Result<TokenStream2> {
    let func: ItemFn = syn::parse2(item)?;
    let options = BenchOptions::parse(attr)?;
    let sig = &func.sig;

    if let Some(asyncness) = &sig.asyncness {
        return Err(syn::Error::new_spanned(
            asyncness,
            "async benches are not supported",
        ));
    }
    if let Some(abi) = &sig.abi {
        return Err(syn::Error::new_spanned(
            abi,
            "extern-ABI benches are not supported",
        ));
    }
    if let Some(receiver) = sig
        .inputs
        .iter()
        .find(|arg| matches!(arg, FnArg::Receiver(_)))
    {
        return Err(syn::Error::new_spanned(
            receiver,
            "bench on methods is not supported; use a free function",
        ));
    }
    if options.types.is_none() && !sig.generics.params.is_empty() {
        return Err(syn::Error::new_spanned(
            &sig.generics,
            "generic benches require `types = [...]` listing one instantiation per entry",
        ));
    }
    if options.types.is_some() && sig.generics.params.len() != 1 {
        return Err(syn::Error::new_spanned(
            &sig.generics,
            "`types = [...]` requires a bench fn generic over exactly one type parameter",
        ));
    }

    let base_name = options
        .name
        .as_ref()
        .map_or_else(|| ident_name(&sig.ident), LitStr::value);
    let fn_ident = &sig.ident;
    let tp_option = options.throughput.as_ref();

    let entries: Vec<BenchEntry> = if let Some(exprs) = &options.args {
        if sig.inputs.len() != 1 {
            return Err(syn::Error::new_spanned(
                &sig.inputs,
                "`args` instantiates exactly one function parameter",
            ));
        }
        let FnArg::Typed(pat_type) = &sig.inputs[0] else {
            unreachable!("receiver inputs were rejected above");
        };
        if matches!(*pat_type.ty, Type::ImplTrait(_)) {
            return Err(syn::Error::new_spanned(
                &pat_type.ty,
                "`args` requires an explicit parameter type",
            ));
        }
        // Reference lifetimes extend to 'static: the value lives in a static.
        let ty: Type = if let Type::Reference(reference) = &*pat_type.ty {
            let mut reference = reference.clone();
            reference.lifetime = Some(parse_quote!('static));
            Type::Reference(reference)
        } else {
            (*pat_type.ty).clone()
        };
        // Named parameter a throughput expression may reference;
        // destructuring patterns have no single name to bind.
        let param_ident = match &*pat_type.pat {
            syn::Pat::Ident(pat_ident) => Some(pat_ident.ident.clone()),
            _ => None,
        };
        // A throughput expression referencing a field of a destructuring
        // pattern has no binding the thunk can create, and the raw
        // expression would fail later with an unlocated "cannot find
        // value" error; reject it at the pattern with the rule.
        if let (None, Some(option)) = (&param_ident, tp_option) {
            let bound = pattern_idents(&pat_type.pat);
            if bound
                .iter()
                .any(|ident| mentions_ident(&option.expr().to_token_stream(), ident))
            {
                return Err(syn::Error::new_spanned(
                    &*pat_type.pat,
                    "a throughput expression may reference an `args` parameter only through a \
                     simple identifier; this destructuring pattern binds no single name",
                ));
            }
        }
        reject_duplicate_args(exprs, &base_name)?;
        exprs
            .iter()
            .enumerate()
            .map(|(i, expr)| {
                let name = format_ident!("__tourbillon_entry_{i}");
                // The arg value static is hoisted next to the entry so the
                // throughput thunk reads the same lazily built value.
                let arg_static = format_ident!("__tourbillon_arg_{i}");
                let id = format!("{}/{}", base_name, arg_id_suffix(expr));
                let code = quote! {
                    static #arg_static: ::std::sync::LazyLock<#ty> =
                        ::std::sync::LazyLock::new(|| #expr);
                    fn #name(run: &mut dyn FnMut()) {
                        run();
                        let value =
                            ::std::hint::black_box(::core::clone::Clone::clone(&*#arg_static));
                        ::std::hint::black_box(#fn_ident(value));
                    }
                };
                // The probe joins the built value at body-build time and
                // clones (and drops) it once per call, so the probe
                // isolates exactly the per-execution clone the entry fn
                // above performs inside the timing loop.
                let probe_name = format_ident!("__tourbillon_probe_{i}");
                let probe = quote! {
                    fn #probe_name() -> ::std::boxed::Box<dyn ::core::ops::FnMut()> {
                        ::std::hint::black_box(&*#arg_static);
                        ::std::boxed::Box::new(move || {
                            ::std::hint::black_box(
                                ::core::clone::Clone::clone(&*#arg_static),
                            );
                        })
                    }
                };
                let tp_thunk = tp_option.map(|option| {
                    let tp_name = format_ident!("__tourbillon_tp_{i}");
                    let variant = option.variant();
                    let tp_expr = option.expr();
                    // Bind the parameter to a clone of the lazily built
                    // arg value, so the expression sees what the entry
                    // runs with; evaluated at most once per process, at first use.
                    let body = match &param_ident {
                        Some(param)
                            if mentions_ident(&tp_expr.to_token_stream(), &param.to_string()) =>
                        {
                            quote! {
                                let #param =
                                    ::core::clone::Clone::clone(&*#arg_static);
                                ::tourbillon::Throughput::#variant(#tp_expr)
                            }
                        },
                        _ => quote! { ::tourbillon::Throughput::#variant(#tp_expr) },
                    };
                    throughput_thunk(&tp_name, &body)
                });
                BenchEntry {
                    id,
                    name,
                    code,
                    probe: Some(probe),
                    tp_thunk,
                }
            })
            .collect()
    } else if let Some(types) = &options.types {
        let Some(syn::GenericParam::Type(tp)) = sig.generics.params.first() else {
            return Err(syn::Error::new_spanned(
                &sig.generics,
                "`types = [...]` requires the bench fn to be generic over a type parameter",
            ));
        };
        let type_param = tp.ident.to_string();
        reject_duplicate_types(types, &base_name)?;
        types
            .iter()
            .enumerate()
            .map(|(i, ty)| {
                let name = format_ident!("__tourbillon_entry_{i}");
                let id = format!("{}/{}", base_name, type_name(ty));
                let code = quote! {
                    fn #name(run: &mut dyn FnMut()) {
                        run();
                        ::std::hint::black_box(#fn_ident::<#ty>());
                    }
                };
                let tp_thunk = tp_option.map(|option| {
                    let tp_name = format_ident!("__tourbillon_tp_{i}");
                    let variant = option.variant();
                    // The expression sees the concrete type of this entry.
                    let expr = substitute_ident(
                        option.expr().to_token_stream(),
                        &type_param,
                        &ty.to_token_stream(),
                    );
                    let body = quote! { ::tourbillon::Throughput::#variant(#expr) };
                    throughput_thunk(&tp_name, &body)
                });
                BenchEntry {
                    id,
                    name,
                    code,
                    probe: None,
                    tp_thunk,
                }
            })
            .collect()
    } else {
        if !sig.inputs.is_empty() {
            return Err(syn::Error::new_spanned(
                &sig.inputs,
                "bench fn takes an argument; provide `args = [...]` or make it zero-argument",
            ));
        }
        let name = format_ident!("__tourbillon_entry_0");
        let code = quote! {
            fn #name(run: &mut dyn FnMut()) {
                run();
                ::std::hint::black_box(#fn_ident());
            }
        };
        let tp_thunk = tp_option.map(|option| {
            let tp_name = format_ident!("__tourbillon_tp_0");
            let variant = option.variant();
            let expr = option.expr();
            let body = quote! { ::tourbillon::Throughput::#variant(#expr) };
            throughput_thunk(&tp_name, &body)
        });
        vec![BenchEntry {
            id: base_name.clone(),
            name,
            code,
            probe: None,
            tp_thunk,
        }]
    };

    let tags = tags_expr(&options.tags);
    let mut fns = Vec::with_capacity(2 * entries.len());
    let mut registers = Vec::with_capacity(entries.len());
    for (i, entry) in entries.iter().enumerate() {
        let id = LitStr::new(&entry.id, Span::call_site());
        let name = &entry.name;
        fns.push(&entry.code);
        if let Some(probe) = &entry.probe {
            fns.push(probe);
        }
        if let Some(thunk) = &entry.tp_thunk {
            fns.push(thunk);
        }
        // Generated thunk fn items coerce to the registry's fn-pointer
        // fields; a bench without throughput registers `None` and carries
        // no thunk at all.
        let tp_name = format_ident!("__tourbillon_tp_{i}");
        let throughput = if entry.tp_thunk.is_some() {
            quote!(::core::option::Option::Some(#tp_name))
        } else {
            quote!(::core::option::Option::None)
        };
        let probe_name = format_ident!("__tourbillon_probe_{i}");
        let clone_probe = if entry.probe.is_some() {
            quote!(::core::option::Option::Some(#probe_name))
        } else {
            quote!(::core::option::Option::None)
        };
        let min_samples = if let Some(n) = options.min_samples {
            quote!(::core::option::Option::Some(#n))
        } else {
            quote!(::core::option::Option::None)
        };
        registers.push(quote! {
            ::tourbillon::__tourbillon_register_bench! {
                module_path: ::core::module_path!(),
                name: #id,
                tags: #tags,
                throughput: #throughput,
                min_samples: #min_samples,
                clone_probe: #clone_probe,
                f: #name,
            }
        });
    }

    Ok(quote! {
        #func
        const _: () = {
            #(#fns)*
            #(#registers)*
        };
    })
}

fn expand_bench_group(attr: TokenStream2, item: TokenStream2) -> syn::Result<TokenStream2> {
    let options = GroupOptions::parse(attr)?;
    let module: ItemMod = syn::parse2(item)?;
    if module.content.is_none() {
        return Err(syn::Error::new_spanned(
            &module,
            "bench_group requires an inline module body",
        ));
    }
    // The module-path component keeps the raw-identifier prefix:
    // `module_path!()` inside `mod r#match` prints `...::r#match`, so
    // the registered group path must carry the same text for the
    // registry's prefix matching to compose the group. The default
    // display name strips the prefix.
    let mod_ident = module.ident.to_string();
    let group_name = options
        .name
        .as_ref()
        .map_or_else(|| ident_name(&module.ident), LitStr::value);
    let mod_name = LitStr::new(&mod_ident, Span::call_site());
    let group_name = LitStr::new(&group_name, Span::call_site());
    let tags = tags_expr(&options.tags);
    // Group-level throughput: one deferred thunk (evaluated at most
    // once per process at first use), applied to every contained bench
    // that does not declare its own.
    let (thunk, throughput) = match &options.throughput {
        Some(option) => {
            let tp = format_ident!("__tourbillon_group_tp");
            let variant = option.variant();
            let expr = option.expr();
            let body = quote! { ::tourbillon::Throughput::#variant(#expr) };
            (
                throughput_thunk(&tp, &body),
                quote!(::core::option::Option::Some(#tp)),
            )
        },
        None => (TokenStream2::new(), quote!(::core::option::Option::None)),
    };
    Ok(quote! {
        #module
        const _: () = {
            #thunk
            ::tourbillon::__tourbillon_register_group! {
                module_path: ::core::concat!(::core::module_path!(), "::", #mod_name),
                name: #group_name,
                tags: #tags,
                throughput: #throughput,
            }
        };
    })
}

fn expand_main(attr: TokenStream2, item: TokenStream2) -> syn::Result<TokenStream2> {
    if !attr.is_empty() {
        return Err(syn::Error::new_spanned(
            attr,
            "#[tourbillon::main] takes no options",
        ));
    }
    let func: ItemFn = syn::parse2(item)?;
    let sig = &func.sig;
    if sig.ident != "main" {
        return Err(syn::Error::new_spanned(
            sig,
            "#[tourbillon::main] must be applied to `fn main()`",
        ));
    }
    if !sig.generics.params.is_empty()
        || !sig.inputs.is_empty()
        || sig.asyncness.is_some()
        || sig.constness.is_some()
        || sig.abi.is_some()
    {
        return Err(syn::Error::new_spanned(
            sig,
            "#[tourbillon::main] expects a plain `fn main()`",
        ));
    }
    // The generated entry point runs the harness main, so a written body
    // would be silently dropped; an empty stub is the only shape whose
    // intent matches what runs.
    if !func.block.stmts.is_empty() {
        return Err(syn::Error::new_spanned(
            func.block,
            "#[tourbillon::main] ignores the fn body; write an empty `fn main() {}` stub",
        ));
    }
    let attrs = &func.attrs;
    Ok(quote! {
        #(#attrs)*
        fn main() {
            ::tourbillon::main()
        }
    })
}

#[cfg(test)]
mod tests {
    use quote::quote;

    use super::*;

    /// Run `expand_bench` over quoted attribute and item streams; the
    /// error text is the user-facing diagnostic.
    fn expand_bench_str(attr: TokenStream2, item: TokenStream2) -> Result<String, String> {
        expand_bench(attr, item)
            .map(|tokens| tokens.to_string())
            .map_err(|err| err.to_string())
    }

    /// `expand_main`'s counterpart for the entry-point stub.
    fn expand_main_str(item: TokenStream2) -> Result<String, String> {
        expand_main(TokenStream2::new(), item)
            .map(|tokens| tokens.to_string())
            .map_err(|err| err.to_string())
    }

    /// `expand_bench_group`'s counterpart for group modules.
    fn expand_bench_group_str(attr: TokenStream2, item: TokenStream2) -> Result<String, String> {
        expand_bench_group(attr, item)
            .map(|tokens| tokens.to_string())
            .map_err(|err| err.to_string())
    }

    #[test]
    fn duplicate_args_values_are_rejected() {
        let err = expand_bench_str(
            quote!(args = [1, 1]),
            quote!(
                fn f(n: u64) {
                    std::hint::black_box(n);
                }
            ),
        )
        .expect_err("duplicate args values must fail expansion");
        assert!(err.contains("duplicate `args` value"), "{err}");
        assert!(err.contains("f/1"), "{err}");
    }

    #[test]
    fn duplicate_types_entries_are_rejected() {
        let err = expand_bench_str(
            quote!(types = [u32, u32]),
            quote!(
                fn f<T: Default>() {
                    std::hint::black_box(T::default());
                }
            ),
        )
        .expect_err("duplicate types entries must fail expansion");
        assert!(err.contains("duplicate `types` entry"), "{err}");
        assert!(err.contains("f/u32"), "{err}");
    }

    #[test]
    fn main_with_a_written_body_is_rejected() {
        let err = expand_main_str(quote!(
            fn main() {
                do_something();
            }
        ))
        .expect_err("a written main body must fail expansion");
        assert!(err.contains("ignores the fn body"), "{err}");
        expand_main_str(quote!(
            fn main() {}
        ))
        .expect("an empty stub expands");
    }

    #[test]
    fn duplicate_group_names_are_rejected() {
        let err = expand_bench_group_str(
            quote!(name = "a", name = "b"),
            quote!(
                mod m {}
            ),
        )
        .expect_err("a repeated `name` option must fail expansion");
        assert!(err.contains("more than once"), "{err}");
    }

    #[test]
    fn throughput_referencing_a_destructured_param_is_rejected() {
        let err = expand_bench_str(
            quote!(args = [Point { x: 1 }], bytes = 8 * x),
            quote!(
                fn f(Point { x }: Point) {
                    std::hint::black_box(&x);
                }
            ),
        )
        .expect_err("a throughput on a destructured `args` parameter must fail");
        assert!(err.contains("simple identifier"), "{err}");
        // A throughput that references nothing the pattern binds still
        // expands.
        expand_bench_str(
            quote!(args = [Point { x: 1 }], bytes = 8),
            quote!(
                fn f(Point { x }: Point) {
                    std::hint::black_box(&x);
                }
            ),
        )
        .expect("unreferenced throughput on a destructured pattern expands");
    }

    #[test]
    fn raw_ident_group_modules_compose_their_path() {
        // A group on `mod r#match` registers the module path with its
        // raw prefix, matching what `module_path!()` prints for benches
        // inside the module, and defaults the display name to the
        // stripped identifier.
        let tokens = expand_bench_group_str(
            quote!(),
            quote!(
                mod r#match {
                    #[tourbillon::bench]
                    fn leaf() {}
                }
            ),
        )
        .expect("raw ident group modules expand");
        assert!(tokens.contains("\"r#match\""), "{tokens}");
        assert!(tokens.contains("\"match\""), "{tokens}");
    }

    #[test]
    fn min_samples_option_parses_and_rejects_bad_values() {
        // The floor reaches the registry entry as a plain usize option;
        // malformed values fail expansion with a located message.
        let tokens = expand_bench_str(
            quote!(min_samples = 16),
            quote!(
                fn f() {}
            ),
        )
        .expect("min_samples expands");
        assert!(
            tokens.contains("min_samples") && tokens.contains("16usize"),
            "{tokens}"
        );
        let plain = expand_bench_str(
            quote!(),
            quote!(
                fn f() {}
            ),
        )
        .expect("no options expand");
        assert!(
            plain.contains("min_samples") && !plain.contains(":: core :: option :: Option :: Some"),
            "{plain}"
        );
        let err = expand_bench_str(
            quote!(min_samples = 16, min_samples = 32),
            quote!(
                fn f() {}
            ),
        )
        .expect_err("a repeated min_samples must fail expansion");
        assert!(err.contains("more than once"), "{err}");
        let err = expand_bench_str(
            quote!(min_samples = -1),
            quote!(
                fn f() {}
            ),
        )
        .expect_err("a negative floor must fail expansion");
        assert!(err.contains("non-negative integer"), "{err}");
        let err = expand_bench_str(
            quote!(min_samples = "x"),
            quote!(
                fn f() {}
            ),
        )
        .expect_err("a non-integer floor must fail expansion");
        assert!(err.contains("non-negative integer"), "{err}");
    }

    #[test]
    fn arg_id_suffixes_are_compact() {
        // Tokens join without whitespace and groups keep their
        // delimiters: `Point { x: 1 }` becomes one `Point{x:1}` suffix,
        // not the spaced-out token-stream display.
        let tokens = expand_bench_str(
            quote!(args = [Point { x: 1 }, 1 + 1]),
            quote!(
                fn f(p: Point) {
                    std::hint::black_box(&p);
                }
            ),
        )
        .expect("distinct args values expand");
        assert!(tokens.contains("f/Point{x:1}"), "{tokens}");
        assert!(tokens.contains("f/1+1"), "{tokens}");
    }

    #[test]
    fn args_entries_register_a_clone_probe_and_others_register_none() {
        // `args` entries generate a probe fn that joins the lazily built
        // value and clones it once per call, and register it under
        // `clone_probe`; `types` and plain entries register `None`, so
        // the runtime reports no clone share for them.
        let args = expand_bench_str(
            quote!(args = [vec![1u64]]),
            quote!(
                fn f(v: Vec<u64>) {
                    std::hint::black_box(v.len());
                }
            ),
        )
        .expect("args expands");
        assert!(args.contains("__tourbillon_probe_0"), "{args}");
        assert!(
            args.contains(
                "clone_probe : :: core :: option :: Option :: Some (__tourbillon_probe_0)"
            ),
            "the args entry registers its probe: {args}"
        );
        let types = expand_bench_str(
            quote!(types = [u32]),
            quote!(
                fn f<T: Default>() {
                    std::hint::black_box(T::default());
                }
            ),
        )
        .expect("types expands");
        assert!(!types.contains("__tourbillon_probe"), "{types}");
        assert!(
            types.contains("clone_probe : :: core :: option :: Option :: None"),
            "the types entry registers no probe: {types}"
        );
        let plain = expand_bench_str(
            quote!(),
            quote!(
                fn f() {}
            ),
        )
        .expect("plain expands");
        assert!(
            plain.contains("clone_probe : :: core :: option :: Option :: None"),
            "the plain entry registers no probe: {plain}"
        );
    }
}
