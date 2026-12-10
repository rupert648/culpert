//! Procedural macros for culpert. End users get these via
//! `culpert::span_fn` — the `culpert` crate re-exports them with the
//! correct crate path. Don't depend on this crate directly.

use proc_macro::TokenStream;
use quote::quote;
use syn::{parse_macro_input, ItemFn, LitStr};

/// `#[culpert::span_fn]` or `#[culpert::span_fn("name")]` — wraps the
/// function body in a [`culpert::scope::Scope`](https://docs.rs/culpert/latest/culpert/scope/struct.Scope.html)
/// guard so allocations performed inside the function are attributed to
/// the named span via [`culpert::scope::LocalSpanContext`].
///
/// When invoked without an argument (`#[culpert::span_fn]`), the span name
/// defaults to the function's identifier.
///
/// Independent of any external tracer (foundations / tracing crate). The
/// attribution works regardless of trace sampling rate, because culpert
/// owns the scope stack directly.
///
/// # Sync and async
///
/// For sync functions, the macro inserts an RAII scope guard that covers
/// the entire function body.
///
/// For async functions, the macro wraps the body in a
/// [`culpert::ScopedFuture`](https://docs.rs/culpert/latest/culpert/struct.ScopedFuture.html)
/// that enters/exits the scope around each `poll()`. The parent span is
/// captured at the call site (from the caller's thread-local scope
/// stack), so parent-child relationships are preserved even when the
/// async task migrates between executor threads.
///
/// # Example
///
/// ```ignore
/// #[culpert::span_fn]
/// fn render_template(input: &Input) -> Output {
///     // attributed to span "render_template"
/// }
///
/// #[culpert::span_fn("custom_fetch")]
/// async fn fetch_data(url: &str) -> Data {
///     // allocations across .await points are attributed to "custom_fetch"
///     let resp = client.get(url).await;
///     resp.json().await
/// }
/// ```
#[proc_macro_attribute]
pub fn span_fn(attr: TokenStream, item: TokenStream) -> TokenStream {
    let func = parse_macro_input!(item as ItemFn);
    let name: LitStr = if attr.is_empty() {
        let ident = &func.sig.ident;
        LitStr::new(&ident.to_string(), ident.span())
    } else {
        parse_macro_input!(attr as LitStr)
    };

    let attrs = &func.attrs;
    let vis = &func.vis;
    let sig = &func.sig;
    let block = &func.block;

    let expanded = if func.sig.asyncness.is_some() {
        quote! {
            #(#attrs)*
            #vis #sig {
                ::culpert::ScopedFuture::new(#name, async move #block).await
            }
        }
    } else {
        quote! {
            #(#attrs)*
            #vis #sig {
                let __culpert_scope = ::culpert::scope::enter(#name);
                #block
            }
        }
    };

    expanded.into()
}
