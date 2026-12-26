// C backend. stage1/codegen.bastio produces the same output (stage1/difftest.sh),
// so a change here needs the same change there, and to the copied preludes in
// stage1/cprelude.bastio.
//
// Zero overhead: everything the verifier proved is erased here. There are no
// bounds checks, no overflow checks and no length bookkeeping beyond the
// `len` field the program itself can read. Specifications, invariants and
// asserts produce no code at all, and so does every capability's ghost
// state: a Frame or PageTable is just a physical address at run time, and
// Serial, Mmu and Cpu are empty tokens.
//
// The preludes below are the trusted runtime of each target (listed in
// docs/language.md). They are the only C a Bastio program runs on.

use crate::ast::*;
use std::collections::{HashMap, HashSet};

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Target {
    /// A normal program on a hosted C library. The console is stdin/stdout;
    /// physical pages are simulated with ordinary memory.
    Hosted,
    /// Freestanding x86-64 kernel code: no C library. The console is COM1,
    /// memory comes from a fixed arena, and the entry point is `bst_kmain`.
    /// The platform (boot code) provides the trap entry points `bst_cpu_enter`
    /// and `bst_cpu_wait` and the kernel's top-level table `bst_kernel_pml4`.
    Kernel,
    /// A user program under a Bastio kernel: the console and process control
    /// are system calls (`int 0x80`), and the entry point is `bst_umain`.
    User,
}

struct Gen<'a> {
    /// `&mut` parameters of the current function: their C value is a pointer.
    mut_params: HashSet<String>,
    blobs: &'a mut Vec<Vec<u8>>,
    /// Counter for the temporaries that hold a `match` scrutinee.
    tmps: usize,
    /// The type of every variable declared so far in this function (a name
    /// reused in a later scope is overwritten, as code is emitted in order).
    types: HashMap<String, Type>,
    sigs: &'a HashMap<String, crate::check::Sig>,
    /// Boxed types used anywhere: each gets a pair of helpers.
    boxed: &'a mut Vec<Type>,
    /// Element types of vectors operated on: each gets a set of helpers.
    vecs: &'a mut Vec<Type>,
    /// The integer type of each arithmetic operator (`FnDef::int_ops`).
    int_ops: &'a HashMap<crate::diag::Pos, Type>,
    /// One argument block and thunk per `smp_run` call, emitted before the
    /// function bodies.
    smps: &'a mut Vec<String>,
}

pub fn emit(p: &Program, target: Target) -> String {
    let sigs = crate::check::signatures(p, target).expect("checked");
    let mut blobs = Vec::new();
    let mut boxed = Vec::new();
    let mut vecs = Vec::new();
    let mut smps = Vec::new();
    let mut bodies = String::new();
    for f in &p.fns {
        let mut g = Gen {
            mut_params: f.params.iter().filter(|p| p.ty.is_mut_ref()).map(|p| p.name.clone()).collect(),
            blobs: &mut blobs,
            tmps: 0,
            types: f.params.iter().map(|p| (p.name.clone(), p.ty.base().clone())).collect(),
            sigs: &sigs,
            boxed: &mut boxed,
            vecs: &mut vecs,
            int_ops: &f.int_ops,
            smps: &mut smps,
        };
        bodies.push_str(&format!("{} {{\n", proto(f)));
        for s in &f.body {
            g.stmt(s, 1, &mut bodies);
        }
        bodies.push_str("}\n\n");
    }
    let mut out = String::new();
    for (_, part) in prelude_parts(target) {
        out.push_str(part);
    }
    let all: Vec<String> = p.structs.iter().map(|d| d.name.clone()).chain(p.enums.iter().map(|d| d.name.clone())).collect();
    out.push_str(&struct_decls(p, &all));
    for t in &vecs {
        let (c, n) = (cty(t), box_helper(t));
        out.push_str(&format!("static void bst_vec_push_{n}(bst_vec *v, {c} x) {{ if (v->len == v->cap) bst_vec_grow(v, sizeof({c})); (({c} *)v->data)[v->len++] = x; }}\n"));
        out.push_str(&format!("static void bst_vec_push_within_{n}(bst_vec *v, {c} x) {{ (({c} *)v->data)[v->len++] = x; }}\n"));
        out.push_str(&format!("static bool bst_vec_try_reserve_{n}(bst_vec *v, uint64_t k) {{ return bst_vec_try_grow(v, k, sizeof({c})); }}\n"));
        out.push_str(&format!("static {c} bst_vec_pop_{n}(bst_vec *v) {{ return (({c} *)v->data)[--v->len]; }}\n"));
        out.push_str(&format!("static {c} bst_vec_get_{n}(bst_vec v, uint64_t i) {{ return (({c} *)v.data)[i]; }}\n"));
        out.push_str(&format!("static void bst_vec_set_{n}(bst_vec *v, uint64_t i, {c} x) {{ (({c} *)v->data)[i] = x; }}\n"));
        out.push_str(&format!("static {c} bst_vec_swap_{n}(bst_vec *v, uint64_t i, {c} x) {{ {c} o = (({c} *)v->data)[i]; (({c} *)v->data)[i] = x; return o; }}\n"));
        out.push_str(&format!("static void bst_vec_free_{n}(bst_vec v) {{ bst_vec_release(v, sizeof({c})); }}\n"));
    }
    for t in &boxed {
        let (c, n) = (cty(t), box_helper(t));
        out.push_str(&format!("static {c} bst_unbox_{n}({c} *p) {{ {c} v = *p; bst_box_free(p, sizeof({c})); return v; }}\n"));
    }
    for (i, b) in blobs.iter().enumerate() {
        out.push_str(&format!("static const unsigned char bst_blob{}[{}] = {{", i, b.len().max(1)));
        for (j, x) in b.iter().enumerate() {
            if j % 24 == 0 {
                out.push('\n');
            }
            out.push_str(&format!("{},", x));
        }
        out.push_str("\n};\n");
    }
    for f in &p.fns {
        out.push_str(&format!("{};\n", proto(f)));
    }
    for s in &smps {
        out.push_str(s);
    }
    out.push('\n');
    out.push_str(&bodies);
    for f in p.fns.iter().filter(|f| f.export) {
        out.push_str(&export_wrapper(f));
    }
    if p.fns.iter().any(|f| f.name == "main") {
        out.push_str(&entry(p, target));
    }
    out
}

/// The C side of an `export fn`: a non-static function under the Bastio
/// name, whose parameters are C types (`&Bytes` is a pointer and a length).
fn export_proto(f: &FnDef) -> String {
    let mut params = Vec::new();
    for prm in &f.params {
        if *prm.ty.base() == Type::Bytes {
            params.push(format!("{}uint8_t *{}", if prm.ty.is_mut_ref() { "" } else { "const " }, prm.name));
            params.push(format!("size_t {}_len", prm.name));
        } else {
            params.push(format!("{} {}", cty(&prm.ty), prm.name));
        }
    }
    let ps = if params.is_empty() { "void".to_string() } else { params.join(", ") };
    format!("{} {}({})", cty(&f.ret), f.name, ps)
}

/// The definition behind `export_proto`. It only converts: a lent buffer
/// becomes a `bst_bytes` (`const` is dropped, which is sound because a
/// `&Bytes` is never written through; see check.rs), and everything else is
/// passed and returned as is.
fn export_wrapper(f: &FnDef) -> String {
    // A lent `&mut Bytes` is a local the callee writes through; the verifier
    // proved it is not replaced (verify.rs, `buffers_kept`), so there is
    // nothing to copy back.
    let mut locals = String::new();
    for prm in f.params.iter().filter(|p| p.ty.is_mut_ref()) {
        locals.push_str(&format!("    bst_bytes m_{0} = {{ (uint64_t){0}_len, {0} }};\n", prm.name));
    }
    let args: Vec<String> = f
        .params
        .iter()
        .map(|prm| {
            if prm.ty.is_mut_ref() {
                format!("&m_{}", prm.name)
            } else if *prm.ty.base() == Type::Bytes {
                format!("(bst_bytes){{ (uint64_t){0}_len, (unsigned char *){0} }}", prm.name)
            } else {
                prm.name.clone()
            }
        })
        .collect();
    let call = format!("f_{}({})", cid(&f.name), args.join(", "));
    let body = if f.ret == Type::Unit { format!("{};", call) } else { format!("return {};", call) };
    format!("{} {{\n{}    {}\n}}\n\n", export_proto(f), locals, body)
}

/// The C header of a library: the types its exported functions return,
/// and their prototypes, each with its postconditions as a comment.
/// `guard` names the include guard.
pub fn header(p: &Program, guard: &str) -> String {
    fn collect(t: &Type, out: &mut Vec<String>) {
        let held: Vec<Type> = match t {
            Type::Struct(n) if !out.contains(n) => {
                out.push(n.clone());
                p_struct(n).fields.iter().map(|f| f.1.clone()).collect()
            }
            Type::Enum(n) if !out.contains(n) => {
                out.push(n.clone());
                p_enum(n).variants.iter().filter_map(|v| v.1.clone()).collect()
            }
            _ => Vec::new(),
        };
        for t in &held {
            collect(t, out);
        }
    }
    fn p_struct(n: &str) -> &'static StructDef {
        struct_def(n).expect("checked")
    }
    fn p_enum(n: &str) -> &'static EnumDef {
        enum_def(n).expect("checked")
    }
    let exports: Vec<&FnDef> = p.fns.iter().filter(|f| f.export).collect();
    let mut types = Vec::new();
    for f in &exports {
        collect(&f.ret, &mut types);
    }
    let mut out = format!(
        "/* generated by bastioc0 -- do not edit */\n#ifndef {g}\n#define {g}\n\n#include <stdbool.h>\n#include <stddef.h>\n#include <stdint.h>\n\n",
        g = guard
    );
    out.push_str(HEADER_NOTES);
    out.push_str("#ifndef BST_BYTES_DEFINED\n#define BST_BYTES_DEFINED\ntypedef struct { uint64_t len; unsigned char *data; } bst_bytes;\n#endif\n\n");
    if !types.is_empty() {
        out.push_str(&struct_decls(p, &types));
        for n in &types {
            if let Some(d) = enum_def(n) {
                let tags: Vec<String> = d.variants.iter().enumerate().map(|(i, (v, _))| format!("bst_e_{}_{} = {}", cid(n), v, i)).collect();
                out.push_str(&format!("enum {{ {} }};\n", tags.join(", ")));
            }
        }
        out.push('\n');
    }
    for f in &exports {
        for e in &f.ensures {
            out.push_str(&format!("/* ensures {} */\n", render(e)));
        }
        out.push_str(&format!("{};\n\n", export_proto(f)));
    }
    out.push_str("#endif\n");
    out
}

const HEADER_NOTES: &str = r#"/* The functions below are written in Bastio and proved memory safe. What
 * they rely on from their C caller, which the proofs cannot check:
 * - a `const uint8_t *p, size_t p_len` pair is readable for p_len bytes and
 *   is not written (by any thread) during the call;
 * - a `uint8_t *p, size_t p_len` pair (a buffer the function writes into) is
 *   readable and writable for p_len bytes, overlaps no other buffer argument,
 *   and is not used by anyone else during the call. The function writes
 *   only inside it and never frees it;
 * - every argument is a valid value of its C type.
 * A returned `bst_bytes` (also inside a returned struct or enum) belongs to
 * the caller: release its `data` with free(). An enum is a struct with a
 * `tag` (the constants below) and a union `u` holding the payload of the
 * variant named by the tag. */
"#;

/// The entry point: builds the capabilities `main` asks for and calls it.
fn entry(p: &Program, target: Target) -> String {
    let main = p.fns.iter().find(|f| f.name == "main").expect("checked");
    let legacy = main.params.len() == 1 && main.params[0].ty == Type::Serial;
    let mut setup = String::new();
    let mut args = Vec::new();
    let mut teardown = String::new();
    if legacy {
        args.push("0".to_string());
    } else {
        for (i, prm) in main.params.iter().enumerate() {
            let t = prm.ty.base();
            let init = match (t, target) {
                (Type::Pool, Target::Kernel) => "bst_pool_init(mbi)",
                (Type::Pool, _) => "bst_pool_init()",
                _ => "0",
            };
            setup.push_str(&format!("    {} c{} = {};\n", cty(t), i, init));
            args.push(format!("&c{}", i));
            if *t == Type::Pool && target == Target::Hosted {
                teardown.push_str(&format!("    bst_pool_fini(c{});\n", i));
            }
        }
    }
    let call = format!("f_main({})", args.join(", "));
    let returns = main.ret == Type::U64;
    match target {
        Target::Hosted => format!(
            "int main(int argc, char **argv) {{\n    bst_argc = argc;\n    bst_argv = argv;\n{}    {}{};\n{}    return {};\n}}\n",
            setup,
            if returns { "uint64_t r = " } else { "(void)" },
            call,
            teardown,
            if returns { "(int)r" } else { "0" }
        ),
        // COM1 is set up only for a kernel that uses `Serial`; one that drives
        // the UART itself through `Ports` gets it untouched.
        Target::Kernel => format!(
            "void bst_kmain(uint64_t mbi) {{\n    bst_mbi = mbi;\n{}{}    (void){};\n}}\n",
            if legacy || main.params.iter().any(|p| *p.ty.base() == Type::Serial) { "    bst_serial_init();\n" } else { "" },
            setup,
            call
        ),
        Target::User => format!("uint64_t bst_umain(void) {{\n{}    uint64_t r = {};\n    bst_flush();\n    return r;\n}}\n", setup, call),
    }
}

const PRELUDE_COMMON: &str = r#"/* generated by bastioc0 -- do not edit */
#include <stdint.h>
#include <stdbool.h>
#include <stddef.h>
typedef struct { uint64_t len; uint64_t *data; } bst_buf;
typedef struct { uint64_t len; const unsigned char *data; } bst_str;
typedef struct { uint64_t len; unsigned char *data; } bst_bytes;
typedef int bst_serial, bst_mmu, bst_cpu, bst_host;   /* capability tokens: no data */
typedef uint64_t bst_frame, bst_pt;         /* a page's physical address */
typedef struct { uint64_t base, size; } bst_pool;
typedef int bst_ports;                      /* capability token: no data */
typedef struct { uint64_t base, count; } bst_portio;
typedef int bst_mmiospace;                  /* capability token: no data */
typedef struct { uint64_t base, len; } bst_mmio;
typedef uint64_t bst_dma;                   /* a lent page's physical address */
typedef uint64_t bst_lease;                 /* the address of the table it holds */
/* Lock[T]: a lock word followed by the T. A spin lock; acquire and release
 * order the accesses to the contents between processors. A processor that
 * has to wait first gives up a parked address space (bst_mmu_exit), as a
 * processor holding a lease never waits, and one that lets go of its last
 * lock gives it up too, unless it entered the table again meanwhile
 * (bst_lock_depth). */
static inline void bst_mmu_settle(void);    /* defined per target */
static inline void bst_lock_depth(int d);   /* defined per target */
#ifndef BST_SPIN_PLAIN
#define BST_SPIN_PLAIN 4096u
#endif
#ifdef BST_LOCKSTAT
/* Diagnostic build (-DBST_LOCKSTAT): per lock, how many times it was taken,
 * how many of those had to wait, and the time spent waiting and holding,
 * in TSC ticks. Read bst_lockstat from a debugger. */
struct bst_ls { uint64_t *w; uint64_t acq, contended, wait, hold, t0; };
struct bst_ls bst_lockstat[8];
static inline struct bst_ls *bst_ls_of(uint64_t *w) {
    for (int i = 0; i < 8; i++) {
        uint64_t *o = 0;
        if (__atomic_load_n(&bst_lockstat[i].w, __ATOMIC_ACQUIRE) == w) return &bst_lockstat[i];
        if (__atomic_compare_exchange_n(&bst_lockstat[i].w, &o, w, 0, __ATOMIC_ACQ_REL, __ATOMIC_ACQUIRE)) return &bst_lockstat[i];
    }
    return &bst_lockstat[7];
}
#endif
static inline void bst_lock_acquire(uint64_t *w) {
#ifdef BST_LOCKSTAT
    uint64_t bst_t0 = __builtin_ia32_rdtsc();
    int bst_waited = 0;
#endif
    while (__atomic_exchange_n(w, 1, __ATOMIC_ACQUIRE)) {
#ifdef BST_LOCKSTAT
        bst_waited = 1;
#endif
        bst_mmu_settle();
        unsigned bst_spins = 0;
        while (__atomic_load_n(w, __ATOMIC_RELAXED)) {
#if defined(__x86_64__) || defined(__i386__)
            if (++bst_spins > BST_SPIN_PLAIN) __asm__ volatile ("pause");
#endif
        }
    }
#ifdef BST_LOCKSTAT
    { struct bst_ls *l = bst_ls_of(w); uint64_t t = __builtin_ia32_rdtsc();
      l->acq++; l->contended += bst_waited; l->wait += t - bst_t0; l->t0 = t; }
#endif
    bst_lock_depth(1);
}
static inline void bst_lock_release(uint64_t *w) {
#ifdef BST_LOCKSTAT
    { struct bst_ls *l = bst_ls_of(w); l->hold += __builtin_ia32_rdtsc() - l->t0; }
#endif
    __atomic_store_n(w, 0, __ATOMIC_RELEASE); bst_lock_depth(-1);
}
static inline bst_buf bst_set(bst_buf b, uint64_t i, uint64_t v) { b.data[i] = v; return b; }
"#;

const PRELUDE_HOSTED: &str = r#"#include <stdio.h>
#include <stdlib.h>
#include <string.h>
static inline void bst_serial_write(bst_serial s, uint64_t b) { (void)s; putchar((int)b); if (b == '\n') fflush(stdout); }
static inline uint64_t bst_serial_read(bst_serial s) { (void)s; fflush(stdout); int c = getchar(); return c == EOF ? 4 : (uint64_t)c; }
static inline void bst_mmu_settle(void) { }
static inline void bst_lock_depth(int d) { (void)d; }

static bst_buf bst_alloc(uint64_t n) {
    bst_buf b;
    b.len = n;
    b.data = (uint64_t *)calloc(n ? n : 1, sizeof(uint64_t));
    if (!b.data) { fputs("Bastio: out of memory\n", stderr); abort(); }
    return b;
}
static bst_buf bst_try_alloc(uint64_t n) {
    bst_buf b;
    b.data = (uint64_t *)calloc(n ? n : 1, sizeof(uint64_t));
    __asm__ volatile ("" : "+r"(b.data)); /* clang drops a calloc that is only freed, and with it the failure */
    b.len = b.data ? n : 0;
    return b;
}
static inline void bst_free(bst_buf b) { free(b.data); }
/* Grow a block of `old` words to `n` words, keeping its contents; the new
 * words are not zeroed (only Vec uses it, and never reads past its length). */
static uint64_t *bst_try_regrow(uint64_t *p, uint64_t old, uint64_t n) {
    (void)old;
    return (uint64_t *)realloc(p, (n ? n : 1) * sizeof(uint64_t));
}
static uint64_t *bst_regrow(uint64_t *p, uint64_t old, uint64_t n) {
    uint64_t *q = bst_try_regrow(p, old, n);
    if (!q) { fputs("Bastio: out of memory\n", stderr); abort(); }
    return q;
}
static inline void bst_print(uint64_t v) { printf("%llu\n", (unsigned long long)v); }

static bst_bytes bst_balloc(uint64_t n) {
    bst_bytes b;
    b.len = n;
    b.data = (unsigned char *)calloc(n ? n : 1, 1);
    if (!b.data) { fputs("Bastio: out of memory\n", stderr); abort(); }
    return b;
}
static bst_bytes bst_try_balloc(uint64_t n) {
    bst_bytes b;
    b.data = (unsigned char *)calloc(n ? n : 1, 1);
    __asm__ volatile ("" : "+r"(b.data)); /* clang drops a calloc that is only freed, and with it the failure */
    b.len = b.data ? n : 0;
    return b;
}
static inline void bst_bfree(bst_bytes b) { free(b.data); }

/* The Host capability: command-line arguments and whole-file I/O. */
static int bst_argc;
static char **bst_argv;
static uint64_t bst_host_argc(bst_host h) { (void)h; return (uint64_t)bst_argc; }
static bst_bytes bst_host_arg(bst_host h, uint64_t i) {
    (void)h;
    if (i >= (uint64_t)bst_argc) return bst_balloc(0);
    const char *a = bst_argv[i];
#ifdef _WIN32
    if (i == 0 && _pgmptr) a = _pgmptr;   /* argv[0] may lack the .exe that opens the file */
#endif
    size_t n = strlen(a);
    bst_bytes b = bst_balloc(n);
    memcpy(b.data, a, n);
    return b;
}
static char *bst_cpath(bst_bytes p) {   /* a NUL-terminated copy; a NUL inside ends the path */
    char *c = (char *)malloc(p.len + 1);
    if (!c) { fputs("Bastio: out of memory\n", stderr); abort(); }
    memcpy(c, p.data, p.len);
    c[p.len] = 0;
#ifdef _WIN32
    if (p.len == 9 && memcmp(c, "/dev/null", 9) == 0) memcpy(c, "NUL", 4);
#endif
    return c;
}
static bool bst_host_read(bst_host h, bst_bytes path, bst_bytes *out) {
    (void)h;
    char *c = bst_cpath(path);
    FILE *f = fopen(c, "rb");
    free(c);
    if (!f) return false;
    size_t cap = 4096, n = 0;
    unsigned char *d = (unsigned char *)malloc(cap);
    if (!d) { fputs("Bastio: out of memory\n", stderr); abort(); }
    size_t got;
    while ((got = fread(d + n, 1, cap - n, f)) > 0) {
        n += got;
        if (n == cap) {
            cap *= 2;
            d = (unsigned char *)realloc(d, cap);
            if (!d) { fputs("Bastio: out of memory\n", stderr); abort(); }
        }
    }
    bool ok = !ferror(f);
    fclose(f);
    if (!ok) { free(d); return false; }
    free(out->data);
    out->len = n;
    out->data = d;
    return true;
}
static bool bst_host_write(bst_host h, bst_bytes path, bst_bytes data) {
    (void)h;
    char *c = bst_cpath(path);
    FILE *f = fopen(c, "wb");
    free(c);
    if (!f) return false;
    bool ok = fwrite(data.data, 1, data.len, f) == data.len;
    return fclose(f) == 0 && ok;
}
static void bst_host_eprint(bst_host h, bst_bytes b) {
    (void)h;
    fflush(stdout);
    fwrite(b.data, 1, b.len, stderr);
}

/* Simulated physical memory: a pool of page-aligned pages from the heap,
 * one run of RAM (see the kernel's bst_pool_init for several). */
#define BST_HOSTED_PAGES 256
static uint64_t bst_run_at[1], bst_run_id[2], bst_runs;
static uint32_t bst_pt_leases[BST_HOSTED_PAGES], bst_shared_refs[BST_HOSTED_PAGES];
#define BST_MMIO_CHECK(b, l) ((void)(b), (void)(l))
#ifdef _WIN32
#include <malloc.h>
#endif
static bst_pool bst_pool_init(void) {
    bst_pool p;
    p.size = BST_HOSTED_PAGES;
#ifdef _WIN32
    p.base = (uint64_t)_aligned_malloc(BST_HOSTED_PAGES * 4096, 4096);
#else
    p.base = (uint64_t)aligned_alloc(4096, BST_HOSTED_PAGES * 4096);
#endif
    if (!p.base) { fputs("Bastio: out of memory\n", stderr); abort(); }
    bst_run_at[0] = p.base;
    bst_run_id[1] = BST_HOSTED_PAGES;
    bst_runs = 1;
    return p;
}
#ifdef _WIN32
static void bst_pool_fini(bst_pool p) { _aligned_free((void *)p.base); }
#else
static void bst_pool_fini(bst_pool p) { free((void *)p.base); }
#endif
"#;

/* Pages and page tables: shared by the hosted simulation and the kernel.
 * An entry is a physical address plus flag bits; slot 0 of a kernel
 * top-level table points at the kernel's own map (not owned). */
const PRELUDE_PAGES: &str = r#"
#define BST_PTE_P 1ull
#define BST_PTE_W 2ull
#define BST_PTE_U 4ull
/* A page the program may write is never one it may run (W^X): the entry
 * has the no-execute bit when it is made writable (pt_put_frame and
 * pt_put_shared with w), and has not when made read-only, so a page is
 * executable if it was mapped read-only (program text) or if the kernel
 * made it so by mapping it again read-only. pt_set_access leaves the bit
 * alone: a page that becomes writable for a copy-on-write fault keeps what
 * its mapping chose. Needs EFER.NXE (boot.S). */
#define BST_PTE_NX (1ull << 63)
#define BST_PTE_ADDR 0x000FFFFFFFFFF000ull
static inline void bst_zero_page(uint64_t a) {
#if defined(__x86_64__)
    void *p = (void *)a;
    uint64_t n = 512;
    __asm__ volatile ("rep stosq" : "+D"(p), "+c"(n) : "a"(0ull) : "memory");
#else
    uint64_t *w = (uint64_t *)a;
    for (int k = 0; k < 512; k++) w[k] = 0;
#endif
}
static inline uint64_t bst_pool_size(bst_pool p) { return p.size; }
/* Page ids are dense over the runs of RAM: run r holds ids bst_run_id[r] up
 * to bst_run_id[r + 1], from address bst_run_at[r]. Most machines have one
 * or two runs, so the loops stop at once. */
static inline uint64_t bst_page_at(uint64_t i) {
    uint64_t r = 0;
    while (r + 1 < bst_runs && i >= bst_run_id[r + 1]) r++;
    return bst_run_at[r] + (i - bst_run_id[r]) * 4096;
}
static inline uint64_t bst_frame_id(bst_frame f) {
    uint64_t r = 0;
    while (r + 1 < bst_runs && f - bst_run_at[r] >= (bst_run_id[r + 1] - bst_run_id[r]) * 4096) r++;
    return bst_run_id[r] + (f - bst_run_at[r]) / 4096;
}
static inline bst_frame bst_pool_take(bst_pool *p, uint64_t i) {
    uint64_t a = bst_page_at(i);
    (void)p;
    bst_zero_page(a);      /* never leak a page's old contents */
    return a;
}
static inline void bst_pool_give(bst_pool *p, bst_frame f) { (void)p; (void)f; }
static inline uint64_t bst_frame_read(bst_frame f, uint64_t w) { return ((uint64_t *)f)[w]; }
static inline void bst_frame_write(bst_frame *f, uint64_t w, uint64_t v) { ((uint64_t *)*f)[w] = v; }
static inline uint64_t bst_frame_read8(bst_frame f, uint64_t o) { return ((unsigned char *)f)[o]; }
static inline void bst_frame_write8(bst_frame *f, uint64_t o, uint64_t v) { ((unsigned char *)*f)[o] = (unsigned char)v; }
static inline void bst_frame_to_bytes(bst_bytes *dst, uint64_t d, bst_frame f, uint64_t o, uint64_t n) {
    if (n) bst_copy_fwd(dst->data + d, (const unsigned char *)f + o, n);
}
static inline void bst_bytes_to_frame(bst_frame *f, uint64_t o, bst_bytes src, uint64_t s, uint64_t n) {
    if (n) bst_copy_fwd((unsigned char *)*f + o, src.data + s, n);
}
static inline void bst_frame_to_frame(bst_frame *d, uint64_t o, bst_frame f, uint64_t s, uint64_t n) {
    if (n) bst_copy_fwd((unsigned char *)*d + o, (const unsigned char *)f + s, n);
}
static inline bst_pt bst_pt_new(bst_frame f, uint64_t level) {
    uint64_t *e = (uint64_t *)f;
    bst_zero_page(f);      /* f may be a page that held data, not a fresh one */
    BST_PT_NEW_HOOK
    return f;
}
static inline bst_frame bst_pt_free(bst_pt t) { return t; }
/* Counts every entry taken out of any table, and every protection change: a processor whose TLB may
 * still hold the entry reloads CR3 before it runs user code again if the
 * count moved since its last load (bst_cpu_run, bst_mmu_enter). Putting an
 * entry into an empty slot needs no reload: x86 caches no translation for
 * a slot that was not present. */
uint64_t bst_pt_gen;
/* A last-level slot the program may not touch (pt_set_access 0) keeps its
 * page with the present bit clear, marked by a bit the CPU ignores in a
 * non-present entry, so the table still owns it. */
#define BST_PTE_HIDDEN 0x400ull
static inline bool bst_pt_has(bst_pt t, uint64_t i) { return (((uint64_t *)t)[i] & (BST_PTE_P | BST_PTE_HIDDEN)) != 0; }
static inline bool bst_pt_writable(bst_pt t, uint64_t i) { return (((uint64_t *)t)[i] & BST_PTE_W) != 0; }
static inline bool bst_pt_accessible(bst_pt t, uint64_t i) { return (((uint64_t *)t)[i] & BST_PTE_P) != 0; }
static inline void bst_pt_set_access(bst_pt *t, uint64_t i, uint64_t a) {
    uint64_t e = ((uint64_t *)*t)[i] & ~(BST_PTE_P | BST_PTE_W | BST_PTE_HIDDEN);
    e |= a == 0 ? BST_PTE_HIDDEN : (BST_PTE_P | (a == 2 ? BST_PTE_W : 0));
    __atomic_store_n(&((uint64_t *)*t)[i], e, __ATOMIC_RELEASE);
    __atomic_fetch_add(&bst_pt_gen, 1, __ATOMIC_SEQ_CST);
}
/* Another processor may be walking the table (it holds a lease on the
 * tree), so an entry is written with one 64-bit store, present bit
 * included, after everything it points to (release order). */
static inline void bst_pt_put(bst_pt *t, uint64_t i, bst_pt c) {
    __atomic_store_n(&((uint64_t *)*t)[i], c | BST_PTE_P | BST_PTE_W | BST_PTE_U, __ATOMIC_RELEASE);
}
static inline void bst_pt_put_frame(bst_pt *t, uint64_t i, bst_frame f, bool w) {
    __atomic_store_n(&((uint64_t *)*t)[i], f | BST_PTE_P | BST_PTE_U | (w ? BST_PTE_W | BST_PTE_NX : 0), __ATOMIC_RELEASE);
}
/* What slot i points to, left in place (pt_borrow). */
static inline uint64_t bst_pt_child(bst_pt t, uint64_t i) { return ((uint64_t *)t)[i] & BST_PTE_ADDR; }
/* Leases outstanding on each top-level table (mmu_enter, mmu_exit), by page
 * number (bst_pt_leases, one per pool page, comes with the pool). A lease this processor parked
 * (bst_mmu_exit) is given back first, so the count is what it would be had
 * the table been left at once. */
static inline void bst_mmu_settle_on(uint64_t t);   /* defined per target */
static inline uint64_t bst_pt_lease_count(bst_pt *t) {
    bst_mmu_settle_on(*t);
    return __atomic_load_n(&bst_pt_leases[bst_frame_id(*t)], __ATOMIC_ACQUIRE);
}
static inline uint64_t bst_pt_take(bst_pt *t, uint64_t i) {
    uint64_t *e = &((uint64_t *)*t)[i];
    uint64_t a = *e & BST_PTE_ADDR;
    *e = 0;
    __atomic_fetch_add(&bst_pt_gen, 1, __ATOMIC_SEQ_CST);
    return a;
}
#define bst_pt_take_frame bst_pt_take
/* Shared pages: how many references (Shared values and pt_dup_shared's
 * reads) each page has, by page number, and a PTE bit the CPU ignores that
 * marks a slot mapping one. The last shared_drop gives the page back. */
#define BST_PTE_SHARED 0x200ull
static inline bst_frame bst_shared_new(bst_frame f) { __atomic_store_n(&bst_shared_refs[bst_frame_id(f)], 1, __ATOMIC_RELEASE); return f; }
static inline bst_frame bst_shared_dup(bst_frame s) { __atomic_fetch_add(&bst_shared_refs[bst_frame_id(s)], 1, __ATOMIC_RELAXED); return s; }
static inline uint64_t bst_shared_drop(bst_pool *p, bst_frame s) {
    uint64_t i = bst_frame_id(s);
    (void)p;
    return __atomic_sub_fetch(&bst_shared_refs[i], 1, __ATOMIC_ACQ_REL) == 0 ? i : ~0ull;
}
static inline uint64_t bst_shared_id(bst_frame s) { return bst_frame_id(s); }
static inline bool bst_pt_shared(bst_pt t, uint64_t i) { return (((uint64_t *)t)[i] & BST_PTE_SHARED) != 0; }
static inline void bst_pt_put_shared(bst_pt *t, uint64_t i, bst_frame s, bool w) {
    __atomic_store_n(&((uint64_t *)*t)[i], s | BST_PTE_P | BST_PTE_U | BST_PTE_SHARED | (w ? BST_PTE_W | BST_PTE_NX : 0), __ATOMIC_RELEASE);
}
#define bst_pt_take_shared bst_pt_take
static inline bst_frame bst_pt_dup_shared(bst_pt t, uint64_t i) { return bst_shared_dup(((uint64_t *)t)[i] & BST_PTE_ADDR); }
/* Dirty pages: taken without zeroing, so whoever takes them (under a lock,
 * say) does not pay for it; they become frames only by being overwritten
 * whole, which can happen later and elsewhere. */
static inline bst_frame bst_pool_take_dirty(bst_pool *p, uint64_t i) { (void)p; return bst_page_at(i); }
static inline uint64_t bst_dirty_id(bst_frame d) { return bst_frame_id(d); }
static inline bst_frame bst_dirty_zero(bst_frame d) { bst_zero_page(d); return d; }
static inline bst_frame bst_frame_copy(bst_frame d, bst_frame src) { bst_copy_fwd((unsigned char *)d, (const unsigned char *)src, 4096); return d; }
#define bst_shared_copy bst_frame_copy
static inline bst_frame bst_dirty_fill(bst_frame d, bst_bytes src, uint64_t s) { bst_copy_fwd((unsigned char *)d, src.data + s, 4096); return d; }
"#;

// The freestanding runtime. Part of the trusted base: the only code that
// touches I/O ports and control registers.
const PRELUDE_KERNEL: &str = r#"
static inline void bst_outb(uint16_t port, uint8_t v) { __asm__ volatile ("outb %0, %1" : : "a"(v), "Nd"(port)); }
static inline uint8_t bst_inb(uint16_t port) { uint8_t v; __asm__ volatile ("inb %1, %0" : "=a"(v) : "Nd"(port)); return v; }

#define BST_COM1 0x3F8
static void bst_serial_init(void) {
    bst_outb(BST_COM1 + 1, 0x00);   /* interrupts off while configuring */
    bst_outb(BST_COM1 + 3, 0x80);   /* DLAB on */
    bst_outb(BST_COM1 + 0, 0x01);   /* 115200 baud */
    bst_outb(BST_COM1 + 1, 0x00);
    bst_outb(BST_COM1 + 3, 0x03);   /* 8N1 */
    bst_outb(BST_COM1 + 2, 0xC7);   /* FIFO on */
    bst_outb(BST_COM1 + 4, 0x0B);   /* DTR, RTS, OUT2 (routes the IRQ line) */
    bst_outb(BST_COM1 + 1, 0x01);   /* interrupt on received data */
}
static inline void bst_serial_write(bst_serial s, uint64_t b) {
    (void)s;
    while ((bst_inb(BST_COM1 + 5) & 0x20) == 0) { }
    bst_outb(BST_COM1, (uint8_t)b);
}
static inline uint64_t bst_serial_read(bst_serial s) {
    (void)s;
    while ((bst_inb(BST_COM1 + 5) & 0x01) == 0) { __asm__ volatile ("pause"); }
    return bst_inb(BST_COM1);
}
static inline uint64_t bst_serial_poll(bst_serial s) {
    (void)s;
    return (bst_inb(BST_COM1 + 5) & 0x01) ? bst_inb(BST_COM1) : 256;
}

static void bst_halt(void) { for (;;) __asm__ volatile ("cli; hlt"); }
static void bst_puts(const char *m) { for (; *m; m++) bst_serial_write(0, (unsigned char)*m); }
static void bst_puthex(uint64_t v) {
    bst_puts("0x");
    for (int i = 60; i >= 0; i -= 4) bst_serial_write(0, (unsigned char)"0123456789abcdef"[(v >> i) & 15]);
}

/* Memory for Buf: a fixed arena with an same-size free list, then the
 * extension bst_pool_init carves from RAM (an eighth of the pool, 6 MiB or more from 24 MiB), so
 * the kernel's own tables can grow with the machine. */
#define BST_ARENA_WORDS (1u << 20)   /* 8 MiB */
static uint64_t bst_arena[BST_ARENA_WORDS];
static uint64_t bst_arena_top = 0;
static uint64_t *bst_arena2, bst_arena2_words, bst_arena2_top;
typedef struct bst_free { uint64_t words; struct bst_free *next; } bst_free_t;
static bst_free_t *bst_free_list = 0;           /* blocks of BST_BINS words or more */
#define BST_BINS 1024
static bst_free_t *bst_bin[BST_BINS];        /* free lists by size: pop in O(1) */
static uint64_t bst_arena_lock;              /* every processor allocates from the one arena */
/* The size of a block: one over 32 words is rounded up to one of eight steps
 * to the next power of two, up to 64 KiB. A free block is used again only for
 * its own size, so a caller that picks many sizes (a system call's lengths)
 * leaves blocks of few sizes behind, not one of each. */
static uint64_t bst_block_words(uint64_t words) {
    if (words <= 32 || words > 8192) return words;
    int s = 60 - __builtin_clzll(words - 1);
    return (((words - 1) >> s) + 1) << s;
}
/* Puts the block f of `words` words on the free list for its size. */
static void bst_give(bst_free_t *f, uint64_t words) {
    f->words = words;
    if (words < BST_BINS) {
        f->next = bst_bin[words];
        bst_bin[words] = f;
    } else {
        f->next = bst_free_list;
        bst_free_list = f;
    }
}
/* An empty buffer with no memory when the arena is full, or would be left with
 * less than `keep` words of its extension. */
static bst_buf bst_take(uint64_t n, uint64_t keep) {
    uint64_t words = (n ? n : 1) + 1;            /* one header word for the size */
    words = bst_block_words(words < 2 ? 2 : words);
    uint64_t *blk = 0;
    bst_lock_acquire(&bst_arena_lock);
    if (words < BST_BINS) {
        bst_free_t *f = bst_bin[words];
        if (f) {
            bst_bin[words] = f->next;
            blk = (uint64_t *)f;
        }
    } else {
        bst_free_t **pp = &bst_free_list;
        for (bst_free_t *f = bst_free_list; f; pp = &f->next, f = f->next) {
            if (f->words == words) {
                *pp = f->next;
                blk = (uint64_t *)f;
                break;
            }
        }
    }
    if (!blk && bst_arena_top + words <= BST_ARENA_WORDS) {
        blk = &bst_arena[bst_arena_top];
        bst_arena_top += words;
        blk[0] = words;
    } else if (!blk && words + keep <= bst_arena2_words - bst_arena2_top) {
        blk = &bst_arena2[bst_arena2_top];
        bst_arena2_top += words;
        blk[0] = words;
    }
    if (!blk) {                                  /* no room left: the front of a bigger free block, as a table that grew leaves */
        bst_free_t **pp = &bst_free_list;
        while (*pp && (*pp)->words < words + 2) pp = &(*pp)->next;
        bst_free_t *f = *pp;
        if (f) {
            uint64_t rest = f->words - words;
            *pp = f->next;
            blk = (uint64_t *)f;
            blk[0] = words;
            bst_give((bst_free_t *)(blk + words), rest);
        }
    }
    bst_lock_release(&bst_arena_lock);
    if (!blk) { bst_buf none = { 0, 0 }; return none; }
    uint64_t *z = blk + 1, zc = words - 1;       /* rep stosq: one string store, not a word at a time */
    __asm__ volatile ("rep stosq" : "+D"(z), "+c"(zc) : "a"(0) : "memory");
    bst_buf b = { n, blk + 1 };
    return b;
}
/* What may fail leaves the last 128 KiB of the extension to what may not, so a
 * table that has grown as far as it can does not stop the kernel. */
static bst_buf bst_try_alloc(uint64_t n) { return bst_take(n, 16384); }
static bst_buf bst_alloc(uint64_t n) {
    bst_buf b = bst_take(n, 0);
    if (!b.data) { bst_puts("bastio: out of memory\n"); bst_halt(); }
    return b;
}
static void bst_free(bst_buf b) {
    if (!b.data) return;
    uint64_t *blk = b.data - 1;
    bst_free_t *f = (bst_free_t *)blk;
    bst_lock_acquire(&bst_arena_lock);
    bst_give(f, blk[0]);
    bst_lock_release(&bst_arena_lock);
}
static void bst_print(uint64_t v) {
    char d[20]; int n = 0;
    do { d[n++] = (char)('0' + v % 10); v /= 10; } while (v);
    while (n) bst_serial_write(0, (unsigned char)d[--n]);
    bst_serial_write(0, '\n');
}

/* Physical pages: every available run of RAM in the Multiboot memory map
 * (flags bit 6; without one, mem_upper's, bit 0) from the end of the kernel
 * image up to bst_ram_limit, where the platform's identity map of RAM stops
 * (1 GiB, the least the boot code maps, if the platform does not define
 * it), at most 2^27 pages (512 GiB: the kernel's first top-level slot).
 * Where the linker script names the image's start (_image_start), the runs
 * from 1 MiB up to it are in the pool as well. The pages the information,
 * the map and the command line sit in are left out of every run.
 * Runs that touch are merged; past BST_RUNS the rest are left out. Page ids
 * are dense over the runs (bst_page_at, bst_frame_id), so holes such as the
 * PCI one below 4 GiB have none. A map outside the first 1 GiB is not read.
 * The front of the run that holds them is carved off for the pool's
 * bookkeeping: two 32-bit counters a page (leases, shared references) and
 * the arena's extension of an eighth of the pool (6 MiB or more from 24 MiB). */
extern char _end[];
/* Where the image starts, if the linker script says: the runs of RAM from
 * 1 MiB up to it join the pool, since nothing else uses them. */
extern char _image_start[] __attribute__((weak));
extern uint64_t bst_kernel_pml4[512];
extern uint64_t bst_ram_limit __attribute__((weak));
#define BST_RUNS 32
#define BST_FRAME_LIMIT (1ull << 27)
static uint64_t bst_run_at[BST_RUNS], bst_run_id[BST_RUNS + 1], bst_runs;
static uint32_t *bst_pt_leases, *bst_shared_refs;
static uint64_t bst_carved_lo, bst_carved_hi;
static uint64_t bst_mbi;
/* Adds [a, b) to the n sorted runs lo/hi, merging the ones it touches. */
static uint64_t bst_run_put(uint64_t *lo, uint64_t *hi, uint64_t n, uint64_t a, uint64_t b) {
    uint64_t m = 0;
    for (uint64_t k = 0; k < n; k++) {
        if (hi[k] < a || b < lo[k]) { lo[m] = lo[k]; hi[m] = hi[k]; m++; }
        else { if (lo[k] < a) a = lo[k]; if (hi[k] > b) b = hi[k]; }
    }
    if (m == BST_RUNS) return m;
    uint64_t k = m;
    while (k > 0 && lo[k - 1] > a) { lo[k] = lo[k - 1]; hi[k] = hi[k - 1]; k--; }
    lo[k] = a; hi[k] = b;
    return m + 1;
}
/* Takes [a, b) (to whole pages) out of the n runs lo/hi, splitting one if the
 * hole is inside it (the lower part only, when the table is full). */
static uint64_t bst_run_cut(uint64_t *lo, uint64_t *hi, uint64_t n, uint64_t a, uint64_t b) {
    a &= ~4095ull;
    b = (b + 4095) & ~4095ull;
    for (uint64_t k = 0; k < n; k++) {
        if (b <= lo[k] || hi[k] <= a) continue;
        if (a <= lo[k] && hi[k] <= b) {
            for (uint64_t j = k + 1; j < n; j++) { lo[j - 1] = lo[j]; hi[j - 1] = hi[j]; }
            n--;
            k--;
        } else if (a <= lo[k]) {
            lo[k] = b;
        } else if (b >= hi[k]) {
            hi[k] = a;
        } else {
            if (n < BST_RUNS) {
                for (uint64_t j = n; j > k + 1; j--) { lo[j] = lo[j - 1]; hi[j] = hi[j - 1]; }
                lo[k + 1] = b;
                hi[k + 1] = hi[k];
                n++;
            }
            hi[k] = a;
        }
    }
    return n;
}
static bst_pool bst_pool_init(uint64_t mbi) {
    uint32_t *info = (uint32_t *)mbi;
    uint64_t base = ((uint64_t)_end + 4095) & ~4095ull;
    uint64_t limit = &bst_ram_limit ? bst_ram_limit : (1ull << 30);
    if (limit > (1ull << 39)) limit = 1ull << 39;
    uint64_t lo[BST_RUNS], hi[BST_RUNS], n = 0;
    if (info && (info[0] & 64) && (uint64_t)info[12] + info[11] <= (1ull << 30)) {
        uint8_t *e = (uint8_t *)(uint64_t)info[12], *stop = e + info[11];
        while (e + 24 <= stop && *(uint32_t *)e >= 20) {
            uint64_t a = *(uint64_t *)(e + 4), len = *(uint64_t *)(e + 12), b = a + len;
            if (b < a) b = ~0ull;
            if (b > limit) b = limit;
            if (&_image_start && *(uint32_t *)(e + 20) == 1 && a < (uint64_t)_image_start) {
                /* Below the image: from 1 MiB (the first holds the BIOS data and the
                 * processors' start-up code) to the image. */
                uint64_t la = a < (1ull << 20) ? (1ull << 20) : a, lb = b < (uint64_t)_image_start ? b : (uint64_t)_image_start;
                la = (la + 4095) & ~4095ull;
                lb &= ~4095ull;
                if (la < lb) n = bst_run_put(lo, hi, n, la, lb);
            }
            if (a < base) a = base;
            if (*(uint32_t *)(e + 20) == 1 && a < b) {
                a = (a + 4095) & ~4095ull;
                b &= ~4095ull;
                if (a < b) n = bst_run_put(lo, hi, n, a, b);
            }
            e += (uint64_t)*(uint32_t *)e + 4;    /* not in 32 bits: 0xFFFFFFFC + 4 would stay put */
        }
        /* What the loader left in RAM and the kernel reads later: the information,
         * the map and the command line. */
        n = bst_run_cut(lo, hi, n, mbi, mbi + 128);
        n = bst_run_cut(lo, hi, n, info[12], (uint64_t)info[12] + info[11]);
        if ((info[0] & 4) && info[4] && info[4] < (1ull << 30)) {
            uint64_t cl = 0;
            while (cl < 4096 && ((uint8_t *)(uint64_t)info[4])[cl]) cl++;
            n = bst_run_cut(lo, hi, n, info[4], (uint64_t)info[4] + cl + 1);
        }
    } else {
        uint64_t b = 64ull << 20;
        if (info && (info[0] & 1)) b = (1ull << 20) + ((uint64_t)info[2] << 10);
        if (b > limit) b = limit;
        b &= ~4095ull;
        if (base < b) n = bst_run_put(lo, hi, n, base, b);
    }
    /* At most 2^27 pages: the top runs go first. */
    uint64_t pages = 0;
    for (uint64_t k = 0; k < n; k++) {
        if (pages + (hi[k] - lo[k]) / 4096 > BST_FRAME_LIMIT) hi[k] = lo[k] + (BST_FRAME_LIMIT - pages) * 4096;
        pages += (hi[k] - lo[k]) / 4096;
    }
    /* The bookkeeping, from the first run with room (the arena extension
     * only if there is room for it too). */
    uint64_t counters = (pages * 8 + 4095) / 4096, ext = pages / 8, r = n;
    if (pages >= 6144 && ext < 1536) ext = 1536;   /* from 24 MiB of pages: at least 6 MiB */
    for (int tries = 0; tries < 2 && r == n; tries++) {
        if (tries) ext = 0;
        for (r = 0; r < n && (hi[r] - lo[r]) / 4096 <= counters + ext; r++) {}
    }
    bst_pool p;
    p.base = base;
    p.size = 0;
    if (r == n) return p;          /* no room even for the counters: no pages */
    uint64_t *w = (uint64_t *)lo[r];
    for (uint64_t k = 0; k < counters * 512; k++) w[k] = 0;
    bst_pt_leases = (uint32_t *)lo[r];
    bst_shared_refs = (uint32_t *)lo[r] + pages;
    bst_arena2 = (uint64_t *)(lo[r] + counters * 4096);
    bst_arena2_words = ext * 512;
    bst_carved_lo = lo[r];
    bst_carved_hi = lo[r] + (counters + ext) * 4096;
    lo[r] = bst_carved_hi;
    for (uint64_t k = 0; k < n; k++) {
        bst_run_at[k] = lo[k];
        bst_run_id[k + 1] = bst_run_id[k] + (hi[k] - lo[k]) / 4096;
    }
    bst_runs = n;
    p.base = lo[0];
    p.size = bst_run_id[n];
    return p;
}
/* The device window overlaps RAM above 2 GiB: claiming pool RAM (or the
 * pool's bookkeeping) as registers would alias pages the proofs hand out,
 * so such a claim stops the machine. Firmware never puts a device there. */
static void bst_mmio_check(uint64_t b, uint64_t l) {
    int bad = l && b < bst_carved_hi && bst_carved_lo < b + l;
    for (uint64_t k = 0; k < bst_runs; k++) {
        uint64_t lo = bst_run_at[k], hi = lo + (bst_run_id[k + 1] - bst_run_id[k]) * 4096;
        if (l && b < hi && lo < b + l) bad = 1;
    }
    if (bad) { bst_puts("bastio: mmio_claim of RAM at "); bst_puthex(b); bst_puts("\n"); bst_halt(); }
}
#define BST_MMIO_CHECK(b, l) bst_mmio_check(b, l)
#define BST_PT_NEW_HOOK if (level == 4) e[0] = ((uint64_t)bst_kernel_pml4[0] & BST_PTE_ADDR) | BST_PTE_P | BST_PTE_W;
"#;

// Bytes on the freestanding targets: carved from the same arena as Buf.
const PRELUDE_BYTES_ARENA: &str = r#"
static bst_bytes bst_balloc(uint64_t n) {
    bst_buf w = bst_alloc((n + 7) / 8);
    bst_bytes b = { n, (unsigned char *)w.data };
    return b;
}
static bst_bytes bst_try_balloc(uint64_t n) {
    bst_buf w = bst_try_alloc((n + 7) / 8);
    bst_bytes b = { w.data ? n : 0, (unsigned char *)w.data };
    return b;
}
static void bst_bfree(bst_bytes b) {
    bst_buf w = { (b.len + 7) / 8, (uint64_t *)b.data };
    bst_free(w);
}
/* Grow a block of `old` words to `n` words, keeping its contents. */
static uint64_t *bst_copy_over(uint64_t *q, uint64_t *p, uint64_t old) {
    if (q && p) {
        for (uint64_t i = 0; i < old; i++) q[i] = p[i];
        bst_buf b = { old, p };
        bst_free(b);
    }
    return q;
}
static uint64_t *bst_regrow(uint64_t *p, uint64_t old, uint64_t n) {
    return bst_copy_over(bst_alloc(n).data, p, old);
}
static uint64_t *bst_try_regrow(uint64_t *p, uint64_t old, uint64_t n) {
    return bst_copy_over(bst_try_alloc(n).data, p, old);
}
"#;

// Child processes (hosted only): posix_spawn with a pipe each way.
const PRELUDE_CHILD: &str = r#"
#include <unistd.h>
#include <fcntl.h>
#include <signal.h>
#ifdef _WIN32
#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <io.h>
#include <process.h>
/* The parent's ends of the pipes are not inherited (_O_NOINHERIT), so closing
 * a child's input reaches it as end of file. */
#define pipe(p) _pipe((p), 65536, _O_BINARY | _O_NOINHERIT)
#else
#include <sys/wait.h>
#include <spawn.h>
extern char **environ;
#endif
typedef struct { intptr_t pid; int in; FILE *out; } bst_child;
/* A child that cannot be started (no such program, no pipes or processes
 * left) behaves like one that exited with 127 without output, which is
 * what a failed exec in the child looks like anyway. */
static bst_child bst_host_spawn(bst_host h, bst_vec argv) {
    (void)h;
    bst_child c = { -1, -1, NULL };
    int to[2], from[2];
    if (argv.len == 0 || pipe(to) != 0) return c;
    if (pipe(from) != 0) { close(to[0]); close(to[1]); return c; }
#ifndef _WIN32
    /* The parent's ends are not inherited by later children, so closing a
     * child's input reaches it as end of file. */
    fcntl(to[1], F_SETFD, FD_CLOEXEC);
    fcntl(from[0], F_SETFD, FD_CLOEXEC);
#endif
    char **av = (char **)malloc((argv.len + 1) * sizeof(char *));
    if (!av) { fputs("Bastio: out of memory\n", stderr); abort(); }
    for (uint64_t i = 0; i < argv.len; i++) av[i] = bst_cpath(((bst_bytes *)argv.data)[i]);
    av[argv.len] = NULL;
    fflush(NULL);
#ifdef _WIN32
    /* CreateProcess with the child's ends as its standard handles, made
     * inheritable only while it starts. */
    intptr_t pid = -1;
    {
        size_t cap = 1;
        for (uint64_t i = 0; i < argv.len; i++) cap += 2 * strlen(av[i]) + 3;
        char *cl = (char *)malloc(cap), *w = cl;
        if (!cl) { fputs("Bastio: out of memory\n", stderr); abort(); }
        for (uint64_t i = 0; i < argv.len; i++) {
            const char *a = av[i];
            int q = !*a || strpbrk(a, " \t\"") != NULL;
            if (i) *w++ = ' ';
            if (q) *w++ = '"';
            size_t b = 0;
            for (; *a; a++) {
                if (*a == '\\') { b++; continue; }
                if (*a == '"') b = 2 * b + 1;
                for (; b; b--) *w++ = '\\';
                *w++ = *a;
            }
            for (b = q ? 2 * b : b; b; b--) *w++ = '\\';
            if (q) *w++ = '"';
        }
        *w = 0;
        HANDLE hin = (HANDLE)_get_osfhandle(to[0]), hout = (HANDLE)_get_osfhandle(from[1]);
        SetHandleInformation(hin, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT);
        SetHandleInformation(hout, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT);
        STARTUPINFOA si;
        PROCESS_INFORMATION pi;
        memset(&si, 0, sizeof si);
        si.cb = sizeof si;
        si.dwFlags = STARTF_USESTDHANDLES;
        si.hStdInput = hin;
        si.hStdOutput = hout;
        si.hStdError = GetStdHandle(STD_ERROR_HANDLE);
        if (CreateProcessA(NULL, cl, NULL, NULL, TRUE, 0, NULL, NULL, &si, &pi)) {
            CloseHandle(pi.hThread);
            pid = (intptr_t)pi.hProcess;
        }
        SetHandleInformation(hin, HANDLE_FLAG_INHERIT, 0);
        SetHandleInformation(hout, HANDLE_FLAG_INHERIT, 0);
        free(cl);
    }
#else
    /* posix_spawn, not fork: the parent's memory is never copied, which a
     * kernel without copy-on-write (BastiOS) cannot do for a large one.
     * The parent's ends are close-on-exec already. */
    int pid = -1;
    posix_spawn_file_actions_t fa;
    if (posix_spawn_file_actions_init(&fa) == 0) {
        if (posix_spawn_file_actions_adddup2(&fa, to[0], 0) != 0 ||
            posix_spawn_file_actions_adddup2(&fa, from[1], 1) != 0 ||
            posix_spawn_file_actions_addclose(&fa, to[0]) != 0 ||
            posix_spawn_file_actions_addclose(&fa, from[1]) != 0 ||
            posix_spawnp(&pid, av[0], &fa, NULL, av, environ) != 0) pid = -1;
        posix_spawn_file_actions_destroy(&fa);
    }
#endif
    for (uint64_t i = 0; i < argv.len; i++) free(av[i]);
    free(av);
    close(to[0]);
    close(from[1]);
    if (pid < 0) { close(to[1]); close(from[0]); return c; }
#ifdef SIGPIPE
    signal(SIGPIPE, SIG_IGN);   /* writing to a child that has exited fails instead */
#endif
    c.pid = pid;
    c.in = to[1];
    c.out = fdopen(from[0], "rb");
    if (!c.out) { fputs("Bastio: out of memory\n", stderr); abort(); }
    return c;
}
static bool bst_child_write(bst_child *c, bst_bytes d) {
    if (c->in < 0) return false;
    uint64_t n = 0;
    while (n < d.len) {
        ssize_t w = write(c->in, d.data + n, d.len - n);
        if (w <= 0) return false;
        n += (uint64_t)w;
    }
    return true;
}
static void bst_child_close(bst_child *c) {
    if (c->in >= 0) { close(c->in); c->in = -1; }
}
static bool bst_child_read_line(bst_child *c, bst_bytes *out) {
    if (!c->out) return false;
    size_t cap = 64, n = 0;
    unsigned char *d = (unsigned char *)malloc(cap);
    if (!d) { fputs("Bastio: out of memory\n", stderr); abort(); }
    int ch;
    while ((ch = getc(c->out)) != EOF && ch != '\n') {
        if (n == cap) {
            cap *= 2;
            d = (unsigned char *)realloc(d, cap);
            if (!d) { fputs("Bastio: out of memory\n", stderr); abort(); }
        }
        d[n++] = (unsigned char)ch;
    }
    if (ch == EOF && n == 0) { free(d); return false; }
#ifdef _WIN32
    if (n && d[n - 1] == '\r') n--;   /* Windows tools end their lines with CRLF */
#endif
    free(out->data);
    out->len = n;
    out->data = d;
    return true;
}
static uint64_t bst_child_wait(bst_child c) {
    bst_child_close(&c);
    if (c.out) fclose(c.out);
    if (c.pid < 0) return 127;
    int st;
#ifdef _WIN32
    if (_cwait(&st, c.pid, 0) < 0) return 255;
    return (uint64_t)(unsigned)st;
#else
    while (waitpid((pid_t)c.pid, &st, 0) < 0) {}
    if (WIFEXITED(st)) return (uint64_t)WEXITSTATUS(st);
    if (WIFSIGNALED(st)) return 128 + (uint64_t)WTERMSIG(st);
    return 255;
#endif
}
/* The environment variable `name`, if it is set. */
static bool bst_host_env(bst_host h, bst_str name, bst_bytes *out) {
    (void)h;
    char *c = bst_cpath((bst_bytes){ name.len, (unsigned char *)name.data });
    const char *v = getenv(c);
    free(c);
    if (!v) return false;
    size_t n = strlen(v);
    bst_bytes b = bst_balloc(n);
    memcpy(b.data, v, n);
    free(out->data);
    *out = b;
    return true;
}
/* The number of processors online (at least 1). */
#if defined(__APPLE__) && !defined(_SC_NPROCESSORS_ONLN)
#define _SC_NPROCESSORS_ONLN 58 /* -std=c11 hides it from <unistd.h> */
#endif
static uint64_t bst_host_cpus(bst_host h) {
    (void)h;
#ifdef _WIN32
    const char *e = getenv("NUMBER_OF_PROCESSORS");
    long n = e ? atol(e) : 1;
#else
    long n = sysconf(_SC_NPROCESSORS_ONLN);
#endif
    return n < 1 ? 1 : (uint64_t)n;
}
"#;

// Bytes operations shared by every target.
const PRELUDE_BYTES: &str = r#"
/* Box[T]: one allocation from the same allocator as Buf. */
static void *bst_box_alloc(uint64_t n) { return bst_alloc((n + 7) / 8).data; }
/* The same, or 0 when out of memory (try_box). */
static void *bst_box_try_alloc(uint64_t n) { return bst_try_alloc((n + 7) / 8).data; }
static void bst_box_free(void *p, uint64_t n) { bst_buf w = { (n + 7) / 8, (uint64_t *)p }; bst_free(w); }

/* Vec[T]: elements in one allocation that doubles when full. A size past
 * 2^60 bytes asks the allocator for more than it can give, so it aborts
 * (out of memory), as `alloc` does. */
typedef struct { uint64_t len, cap; void *data; } bst_vec;
static void bst_vec_release(bst_vec v, uint64_t size) {
    if (v.data) { bst_buf b = { (v.cap * size + 7) / 8, (uint64_t *)v.data }; bst_free(b); }
}
static void bst_vec_grow(bst_vec *v, uint64_t size) {
    uint64_t ncap = v->cap ? v->cap * 2 : 4;
    uint64_t bytes = ncap > (UINT64_C(1) << 60) / size ? ~UINT64_C(0) - 8 : ncap * size;
    v->data = bst_regrow((uint64_t *)v->data, (v->cap * size + 7) / 8, (bytes + 7) / 8);
    v->cap = ncap;
}
/* vec_try_reserve: room for k more elements, or false with the vector
 * unchanged. The capacity stays at most 2^60 elements, as the prover
 * assumes. */
static bool bst_vec_try_grow(bst_vec *v, uint64_t k, uint64_t size) {
    uint64_t lim = (UINT64_C(1) << 60) / size;
    if (k <= v->cap - v->len) return true;
    if (v->len > lim || k > lim - v->len) return false;
    uint64_t ncap = v->len + k;
    if (v->cap <= lim / 2 && v->cap * 2 > ncap) ncap = v->cap * 2;
    uint64_t *d = bst_try_regrow((uint64_t *)v->data, (v->cap * size + 7) / 8, (ncap * size + 7) / 8);
    if (!d) return false;
    v->data = d;
    v->cap = ncap;
    return true;
}
static inline void bst_bset(bst_bytes *b, uint64_t i, uint64_t v) { b->data[i] = (unsigned char)v; }
/* Bulk copies. The prover has shown both ranges in bounds, so there are no
 * checks. Kernels are built with -mgeneral-regs-only and no libc, so on
 * x86-64 a forward copy is one rep movsb where the platform has set
 * bst_copy_erms (CPUID.7:EBX bit 9: fast strings copy by whole cache
 * lines, faster than rep movsq on a page), else rep movsq then rep movsb
 * (an emulator runs rep movsb byte by byte). Nothing here calls memcpy or
 * memmove. */
#if defined(__x86_64__)
uint8_t bst_copy_erms;
#endif
static inline void bst_copy_fwd(unsigned char *d, const unsigned char *s, uint64_t n) {
#if defined(__x86_64__)
    if (!bst_copy_erms) {
        uint64_t w = n >> 3;
        __asm__ volatile ("rep movsq" : "+D"(d), "+S"(s), "+c"(w) : : "memory");
        n &= 7;
    }
    __asm__ volatile ("rep movsb" : "+D"(d), "+S"(s), "+c"(n) : : "memory");
#else
    for (uint64_t k = 0; k < n; k++) d[k] = s[k];
#endif
}
/* Highest byte first, for an overlapping move to a higher address. Not
 * std + rep movsb: an interrupt taken while the direction flag is set would
 * run its handler with it set. The empty asm keeps the compiler from
 * turning the loop into a call to memmove. */
static inline void bst_copy_back(unsigned char *d, const unsigned char *s, uint64_t n) {
    while (n > 0) { n--; d[n] = s[n]; __asm__ volatile ("" : : : "memory"); }
}
static inline void bst_bcopy(bst_bytes *dst, uint64_t d, bst_bytes src, uint64_t s, uint64_t n) {
    if (n) bst_copy_fwd(dst->data + d, src.data + s, n);
}
static inline void bst_bmove(bst_bytes *b, uint64_t d, uint64_t s, uint64_t n) {
    if (n == 0) return;
    if (d <= s || d - s >= n) bst_copy_fwd(b->data + d, b->data + s, n);
    else bst_copy_back(b->data + d, b->data + s, n);
}
static bst_bytes bst_bfrom(bst_str s) {
    bst_bytes b = bst_balloc(s.len);
    for (uint64_t i = 0; i < s.len; i++) b.data[i] = s.data[i];
    return b;
}
"#;

// Kernel-only: CR3 and user mode. The platform supplies the trap machinery.
// I/O ports: claiming and releasing are proof-only, so they compile to
// nothing; an access is one instruction at base + offset. The prover has
// shown the offset is inside the claimed range.
const PRELUDE_PORTS: &str = r#"
static inline bst_portio bst_port_claim(bst_ports *p, uint64_t b, uint64_t c) { (void)p; bst_portio io = { b, c }; return io; }
static inline void bst_port_release(bst_ports *p, bst_portio io) { (void)p; (void)io; }
static inline uint64_t bst_port_base(bst_portio io) { return io.base; }
static inline uint64_t bst_port_count(bst_portio io) { return io.count; }
"#;

// Memory-mapped registers: like ports, claiming is proof-only. The kernel
// platform maps the device window (0x8000_0000 to 2^46) uncached at its
// physical address, so an access is one volatile load or store there.
const PRELUDE_MMIO: &str = r#"
static inline bst_mmio bst_mmio_claim(bst_mmiospace *s, uint64_t b, uint64_t l) { (void)s; BST_MMIO_CHECK(b, l); bst_mmio m = { b, l }; return m; }
static inline void bst_mmio_release(bst_mmiospace *s, bst_mmio m) { (void)s; (void)m; }
static inline uint64_t bst_mmio_base(bst_mmio m) { return m.base; }
static inline uint64_t bst_mmio_len(bst_mmio m) { return m.len; }
"#;

const PRELUDE_MMIO_KERNEL: &str = r#"
/* Device memory above 512 GiB is mapped only in the kernel's tables, so a
 * parked user table (bst_mmu_exit) goes back before it is touched. */
#define BST_MMIO_HIGH(a) do { if ((a) >= (1ull << 39)) bst_mmu_settle(); } while (0)
#define BST_MMIO_RW(w, t) \
    static inline uint64_t bst_mmio_read##w(bst_mmio *m, uint64_t o) { BST_MMIO_HIGH(m->base + o); return *(volatile t *)(uintptr_t)(m->base + o); } \
    static inline void bst_mmio_write##w(bst_mmio *m, uint64_t o, uint64_t v) { BST_MMIO_HIGH(m->base + o); *(volatile t *)(uintptr_t)(m->base + o) = (t)v; }
BST_MMIO_RW(8, uint8_t) BST_MMIO_RW(16, uint16_t) BST_MMIO_RW(32, uint32_t) BST_MMIO_RW(64, uint64_t)
"#;

// Pages lent to devices. A `Dma` is the page's address, like a `Frame`, so
// lending is only a fence: every store before it reaches memory before the
// driver can tell a device where the page is, and taking the page back
// orders the device's writes before later reads. Accesses while lent are
// volatile: the device may read or write the page at any time.
const PRELUDE_DMA: &str = r#"
static inline bst_dma bst_dma_lend(bst_frame f) { __atomic_thread_fence(__ATOMIC_SEQ_CST); return f; }
static inline bst_frame bst_dma_take(bst_dma d) { __atomic_thread_fence(__ATOMIC_SEQ_CST); return d; }
static inline uint64_t bst_dma_id(bst_dma d) { return bst_frame_id(d); }
static inline uint64_t bst_dma_addr(bst_dma d) { return d; }
#define BST_DMA_RW(w, t) \
    static inline uint64_t bst_dma_read##w(bst_dma *d, uint64_t o) { return *(volatile t *)(uintptr_t)(*d + o); } \
    static inline void bst_dma_write##w(bst_dma *d, uint64_t o, uint64_t v) { *(volatile t *)(uintptr_t)(*d + o) = (t)v; }
BST_DMA_RW(8, uint8_t) BST_DMA_RW(16, uint16_t) BST_DMA_RW(32, uint32_t) BST_DMA_RW(64, uint64_t)
/* A copy to or from a lent page is a compiler barrier on both sides, so it
 * stays in order with the volatile accesses around it. */
static inline void bst_dma_to_bytes(bst_bytes *dst, uint64_t d, bst_dma *m, uint64_t o, uint64_t n) {
    __asm__ volatile ("" : : : "memory");
    if (n) bst_copy_fwd(dst->data + d, (const unsigned char *)(uintptr_t)(*m + o), n);
    __asm__ volatile ("" : : : "memory");
}
static inline void bst_bytes_to_dma(bst_dma *m, uint64_t o, bst_bytes src, uint64_t s, uint64_t n) {
    __asm__ volatile ("" : : : "memory");
    if (n) bst_copy_fwd((unsigned char *)(uintptr_t)(*m + o), src.data + s, n);
    __asm__ volatile ("" : : : "memory");
}
"#;

// Hosted programs simulate the window with 1 MiB of memory, indexed by the
// low 20 bits of the address (so registers 1 MiB apart share storage).
const PRELUDE_MMIO_HOSTED: &str = r#"
static unsigned char bst_mmio_cell[1u << 20];
#define BST_MMIO_RW(w, t) \
    static inline uint64_t bst_mmio_read##w(bst_mmio *m, uint64_t o) { t v; memcpy(&v, &bst_mmio_cell[(m->base + o) & 0xFFFFF], sizeof v); return v; } \
    static inline void bst_mmio_write##w(bst_mmio *m, uint64_t o, uint64_t v) { t x = (t)v; memcpy(&bst_mmio_cell[(m->base + o) & 0xFFFFF], &x, sizeof x); }
BST_MMIO_RW(8, uint8_t) BST_MMIO_RW(16, uint16_t) BST_MMIO_RW(32, uint32_t) BST_MMIO_RW(64, uint64_t)
"#;

const PRELUDE_PORTS_KERNEL: &str = r#"
static inline uint64_t bst_pio_in8(bst_portio *io, uint64_t o) { return bst_inb((uint16_t)(io->base + o)); }
static inline uint64_t bst_pio_in16(bst_portio *io, uint64_t o) { uint16_t v; __asm__ volatile ("inw %1, %0" : "=a"(v) : "Nd"((uint16_t)(io->base + o))); return v; }
static inline uint64_t bst_pio_in32(bst_portio *io, uint64_t o) { uint32_t v; __asm__ volatile ("inl %1, %0" : "=a"(v) : "Nd"((uint16_t)(io->base + o))); return v; }
static inline void bst_pio_out8(bst_portio *io, uint64_t o, uint64_t v) { bst_outb((uint16_t)(io->base + o), (uint8_t)v); }
static inline void bst_pio_out16(bst_portio *io, uint64_t o, uint64_t v) { __asm__ volatile ("outw %0, %1" : : "a"((uint16_t)v), "Nd"((uint16_t)(io->base + o))); }
static inline void bst_pio_out32(bst_portio *io, uint64_t o, uint64_t v) { __asm__ volatile ("outl %0, %1" : : "a"((uint32_t)v), "Nd"((uint16_t)(io->base + o))); }
"#;

// Hosted programs have no ports: each port is a cell that remembers the
// last value written to it, so drivers can be tested off the machine.
const PRELUDE_PORTS_HOSTED: &str = r#"
static uint32_t bst_port_cell[65536];
static inline uint64_t bst_pio_in8(bst_portio *io, uint64_t o) { return bst_port_cell[io->base + o] & 0xFF; }
static inline uint64_t bst_pio_in16(bst_portio *io, uint64_t o) { return bst_port_cell[io->base + o] & 0xFFFF; }
static inline uint64_t bst_pio_in32(bst_portio *io, uint64_t o) { return bst_port_cell[io->base + o]; }
static inline void bst_pio_out8(bst_portio *io, uint64_t o, uint64_t v) { bst_port_cell[io->base + o] = (uint32_t)v; }
static inline void bst_pio_out16(bst_portio *io, uint64_t o, uint64_t v) { bst_port_cell[io->base + o] = (uint32_t)v; }
static inline void bst_pio_out32(bst_portio *io, uint64_t o, uint64_t v) { bst_port_cell[io->base + o] = (uint32_t)v; }
"#;

const PRELUDE_KERNEL_CPU: &str = r#"
static inline void bst_load_cr3(uint64_t a) { __asm__ volatile ("mov %0, %%cr3" : : "r"(a) : "memory"); }
static inline uint64_t bst_read_cr3(void) { uint64_t a; __asm__ volatile ("mov %%cr3, %0" : "=r"(a)); return a; }
/* Three words per processor, zero at boot, if the platform keeps them: the
 * table this processor parked (0: none), bst_pt_gen as of its last CR3
 * load, and how many locks it holds. Without them every switch loads CR3
 * at once. */
extern uint64_t *bst_platform_mmu_state(void) __attribute__((weak));
static inline uint64_t *bst_mmu_state(void) { return bst_platform_mmu_state ? bst_platform_mmu_state() : 0; }
/* A platform that gives user code a table of its own, with none of the
 * kernel's memory in it (BastiOS: boot/boot.S loads it in bst_cpu_enter and
 * leaves it at the next trap), defines this symbol and keeps a fourth word
 * with the state. The kernel's tables then stay in CR3 whenever Bastio code
 * runs: entering a table only records it in word 3, for bst_cpu_enter, and
 * the lease is dropped as soon as the processor is done with the table. */
extern const char bst_platform_deferred_cr3 __attribute__((weak));
#define BST_DEFERRED (&bst_platform_deferred_cr3 != 0)
static inline void bst_cr3_load(uint64_t *s, uint64_t a) {
    if (s) s[1] = __atomic_load_n(&bst_pt_gen, __ATOMIC_SEQ_CST);
    bst_load_cr3(a);
}
/* Gives a parked table back: the kernel's tables go into CR3 first, then
 * the lease's count drops, as bst_mmu_exit does without parking. */
static inline void bst_mmu_settle(void) {
    uint64_t *s = bst_mmu_state();
    if (!s || !s[0]) return;
    uint64_t l = s[0];
    s[0] = 0;
    bst_cr3_load(s, (uint64_t)bst_kernel_pml4);
    __atomic_fetch_sub(&bst_pt_leases[bst_frame_id(l)], 1, __ATOMIC_RELEASE);
}
static inline void bst_mmu_settle_on(uint64_t t) {
    uint64_t *s = bst_mmu_state();
    if (s && s[0] == t) bst_mmu_settle();
}
static inline void bst_lock_depth(int d) {
    uint64_t *s = bst_mmu_state();
    if (!s) return;
    s[2] += (uint64_t)(int64_t)d;
    if (s[2] == 0 && s[0]) bst_mmu_settle();
}
static inline void bst_mmu_kernel(bst_mmu *m) { (void)m; bst_mmu_settle(); if (!BST_DEFERRED) bst_load_cr3((uint64_t)bst_kernel_pml4); }
/* A table this processor parked becomes the new lease without a second
 * count. CR3 is loaded only if it holds another table, or if an entry was
 * taken out of some table since the last load (bst_pt_gen). */
static inline bst_lease bst_mmu_enter(bst_mmu *m, bst_pt *t) {
    (void)m;
    uint64_t *s = bst_mmu_state();
    if (BST_DEFERRED) {
        __atomic_fetch_add(&bst_pt_leases[bst_frame_id(*t)], 1, __ATOMIC_SEQ_CST);
        s[3] = *t;
        return *t;
    }
    if (s && s[0] == *t) s[0] = 0;
    else __atomic_fetch_add(&bst_pt_leases[bst_frame_id(*t)], 1, __ATOMIC_SEQ_CST);
    if (!s || bst_read_cr3() != *t || s[1] != __atomic_load_n(&bst_pt_gen, __ATOMIC_SEQ_CST)) bst_cr3_load(s, *t);
    if (s && s[0]) {                    /* another table was parked, and CR3 has left it */
        uint64_t l = s[0];
        s[0] = 0;
        __atomic_fetch_sub(&bst_pt_leases[bst_frame_id(l)], 1, __ATOMIC_RELEASE);
    }
    return *t;
}
/* The count drops only once this processor no longer uses the table. Where
 * the platform keeps bst_mmu_state, the table is parked instead: it stays
 * in CR3 with its lease counted, so a process that runs again next (after
 * a system call, say) costs no TLB flush. Every table maps the kernel's
 * memory the same way (pml4 entry 0, BST_PT_NEW_HOOK), and nothing proved
 * reaches the user window without a lease, so kernel code runs the same
 * either way. The lease goes back (bst_mmu_settle) when the processor
 * enters another table, waits for a lock or an interrupt, lets go of its
 * last lock without entering the table again, touches MMIO above 512 GiB
 * (mapped only in the kernel's tables), returns from its smp_run function,
 * or asks for that table's lease count. So other processors see the lease
 * held no longer than if the process had trapped a moment later. */
static inline void bst_mmu_exit(bst_mmu *m, bst_lease l) {
    (void)m;
    uint64_t *s = bst_mmu_state();
    if (BST_DEFERRED) {
        s[3] = 0;
        __atomic_fetch_sub(&bst_pt_leases[bst_frame_id(l)], 1, __ATOMIC_RELEASE);
        return;
    }
    if (s) {
        s[0] = l;
        return;
    }
    bst_load_cr3((uint64_t)bst_kernel_pml4);
    __atomic_fetch_sub(&bst_pt_leases[bst_frame_id(l)], 1, __ATOMIC_RELEASE);
}
static inline bst_frame bst_pt_free_root(bst_mmu m, bst_pt t) { (void)m; return t; }

/* Saved user registers: rax rbx rcx rdx rsi rdi rbp r8-r15 (0-14), rip (15),
 * rsp (16), rflags (17), error code (18), fault address (19), FS base (20). */
extern uint64_t *bst_platform_ctx(void) __attribute__((const)); /* this processor's saved context, 21 words; the same for the whole of a call, so loops over it call once */
extern uint64_t bst_cpu_enter(void);   /* enter user mode; returns the trap vector */
extern uint64_t bst_cpu_wait(void);    /* sti; hlt; cli; returns the interrupt vector */
static inline uint64_t bst_cpu_get(bst_cpu c, uint64_t r) { (void)c; return bst_platform_ctx()[r]; }
static inline void bst_cpu_set(bst_cpu *c, uint64_t r, uint64_t v) { (void)c; bst_platform_ctx()[r] = v; }
/* The user's x87/SSE state, in a page the kernel owns (the platform has
 * enabled CR4.OSFXSR). fxrstor faults on reserved MXCSR bits, so the load
 * keeps only the defined bits (0-15) while it runs and puts the word back.
 * A platform that has also enabled CR4.OSXSAVE and set XCR0 defines
 * bst_platform_xsave_mask (the components in XCR0, at most 32 bits): the page
 * then holds the XSAVE area, which starts on a 64-byte boundary and must fit it
 * (832 bytes for x87, SSE and AVX), and the load keeps only what the header may
 * say: x87 and SSE are always loaded from the page, the other bits of
 * XSTATE_BV are limited to the mask, and the rest of the header is zero. */
extern uint64_t bst_platform_xsave_mask __attribute__((weak));
static inline uint64_t bst_xsave_mask(void) { return &bst_platform_xsave_mask ? bst_platform_xsave_mask : 0; }
static inline void bst_cpu_fpu_save(bst_cpu *c, bst_frame *f) {
    (void)c;
    uint64_t m = bst_xsave_mask();
    if (m) __asm__ volatile ("xsave64 (%0)" : : "r"(*f), "a"((uint32_t)m), "d"((uint32_t)(m >> 32)) : "memory");
    else __asm__ volatile ("fxsave64 (%0)" : : "r"(*f) : "memory");
}
static inline void bst_cpu_fpu_load(bst_cpu *c, bst_frame f) {
    (void)c;
    uint64_t *w = (uint64_t *)f, w3 = w[3], m = bst_xsave_mask();
    w[3] = w3 & 0xFFFF;                 /* bytes 24-27 are MXCSR, 28-31 its mask (ignored) */
    if (m) {
        w[64] = (w[64] | 3) & m;        /* XSTATE_BV */
        for (int i = 65; i < 72; i++) w[i] = 0;   /* XCOMP_BV and the reserved bytes: the standard format */
        __asm__ volatile ("xrstor64 (%0)" : : "r"(f), "a"((uint32_t)m), "d"((uint32_t)(m >> 32)) : "memory");
    } else __asm__ volatile ("fxrstor64 (%0)" : : "r"(f) : "memory");
    w[3] = w3;                          /* the page reads as it did */
}
static inline uint64_t bst_cpu_run(bst_cpu *c, bst_mmu m) {
    (void)c; (void)m;
    if (BST_DEFERRED) return bst_cpu_enter();    /* it loads the table, which flushes the TLB */
    uint64_t *s = bst_mmu_state();
    /* flush the TLB if pages may have moved since the last load */
    if (!s || s[1] != __atomic_load_n(&bst_pt_gen, __ATOMIC_SEQ_CST)) bst_cr3_load(s, bst_read_cr3());
    return bst_cpu_enter();
}
static inline uint64_t bst_cpu_idle(bst_cpu *c) { (void)c; bst_mmu_settle(); return bst_cpu_wait(); }
extern void bst_platform_smp_start(void (*fn)(void *), void *arg); /* run fn(arg) on every other processor */
extern void bst_platform_smp_join(void);                           /* wait until all of them have returned */
extern uint64_t bst_platform_cpus(void); /* processors running, this one included; 1 to 4096 */
static inline uint64_t bst_cpu_count(bst_cpu c) { (void)c; return bst_platform_cpus(); }
static inline uint64_t bst_cpu_tsc(bst_cpu c) { (void)c; uint32_t lo, hi; __asm__ volatile("rdtsc" : "=a"(lo), "=d"(hi)); return (uint64_t)hi << 32 | lo; }
/* The Multiboot information the loader passed (0: none), and field f of the
 * linear framebuffer it set up, if that is 32-bit RGB and lies below 4 GiB:
 * 0 its address, 1 bytes per line, 2 width and 3 height in pixels, 4 the
 * bit positions of red, green and blue, a byte each. All 0 without one. */
static uint64_t bst_boot_fb(bst_cpu c, uint64_t f) {
    (void)c;
    uint8_t *mb = (uint8_t *)bst_mbi;
    if (!mb || !(*(uint32_t *)mb & (1u << 12)) || mb[109] != 1 || mb[108] != 32) return 0;
    uint64_t addr = *(uint64_t *)(mb + 88), pitch = *(uint32_t *)(mb + 96);
    uint64_t w = *(uint32_t *)(mb + 100), h = *(uint32_t *)(mb + 104);
    if (addr == 0 || addr >= (1ull << 32) || pitch < w * 4 || pitch * h > (1ull << 32) - addr) return 0;    /* no wrap: the verifier takes every field as below 2^32 */
    if (f == 0) return addr;
    if (f == 1) return pitch;
    if (f == 2) return w;
    if (f == 3) return h;
    if (f == 4) return mb[110] | (uint64_t)mb[112] << 8 | (uint64_t)mb[114] << 16;
    return 0;
}
/* Byte `off` of the ACPI table whose signature is `sig` (its four letters
 * as a little-endian number; "DSDT" is the one the FADT points at), or 256
 * past its end or without one. The platform finds the tables. */
extern uint64_t bst_platform_acpi(uint64_t sig, uint64_t off);
static inline uint64_t bst_boot_acpi(bst_cpu c, uint64_t sig, uint64_t off) { (void)c; return bst_platform_acpi(sig, off); }
/* Answer `i` to the platform's query `what` about the machine (its boot
 * command line, memory map, processor, ...: the platform defines them), or
 * 0. Read-only; nothing is promised about the number. */
extern uint64_t bst_platform_info(uint64_t what, uint64_t i);
static inline uint64_t bst_boot_info(bst_cpu c, uint64_t what, uint64_t i) { (void)c; return bst_platform_info(what, i); }

/* Called by the platform on a fault in kernel mode: that is a bug in the
 * trusted base or the compiler, never in verified code. */
void bst_kernel_fault(uint64_t vec, uint64_t rip, uint64_t cr2, uint64_t err) {
    bst_puts("\nbastio: kernel fault, vector "); bst_puthex(vec);
    bst_puts(" rip "); bst_puthex(rip); bst_puts(" cr2 "); bst_puthex(cr2); bst_puts(" err "); bst_puthex(err);
    bst_puts("\n");
    bst_halt();
}
"#;

// User programs: everything goes through system calls (`int 0x80`, number in
// rax, arguments in rdi, rsi, rdx, result in rax). The numbers are the
// BastiOS ABI.
const PRELUDE_USER: &str = r#"
static inline void bst_mmu_settle(void) { }
static inline void bst_lock_depth(int d) { (void)d; }
enum { BST_SYS_EXIT, BST_SYS_WRITE, BST_SYS_READ, BST_SYS_SPAWN, BST_SYS_WAIT, BST_SYS_YIELD,
       BST_SYS_GETPID, BST_SYS_INFO, BST_SYS_PS, BST_SYS_KILL, BST_SYS_POWEROFF };
static inline uint64_t bst_sys(uint64_t n, uint64_t a, uint64_t b, uint64_t c) {
    uint64_t r;
    __asm__ volatile ("int $0x80" : "=a"(r) : "a"(n), "D"(a), "S"(b), "d"(c) : "memory");
    return r;
}
static unsigned char bst_out[256];
static uint64_t bst_out_n;
static void bst_flush(void) {
    if (bst_out_n) bst_sys(BST_SYS_WRITE, (uint64_t)bst_out, bst_out_n, 0);
    bst_out_n = 0;
}
static inline void bst_serial_write(bst_serial s, uint64_t b) {
    (void)s;
    bst_out[bst_out_n++] = (unsigned char)b;
    if (b == '\n' || bst_out_n == sizeof bst_out) bst_flush();
}
static inline uint64_t bst_serial_read(bst_serial s) { (void)s; bst_flush(); return bst_sys(BST_SYS_READ, 0, 0, 0); }

#define BST_ARENA_WORDS (1u << 13)   /* 64 KiB */
static uint64_t bst_arena[BST_ARENA_WORDS];
static uint64_t bst_arena_top = 0;
typedef struct bst_free { uint64_t words; struct bst_free *next; } bst_free_t;
static bst_free_t *bst_free_list = 0;
/* An empty buffer with no memory when the arena is full. */
static bst_buf bst_try_alloc(uint64_t n) {
    uint64_t words = (n ? n : 1) + 1;
    if (words < 2) words = 2;
    bst_free_t **pp = &bst_free_list;
    for (bst_free_t *f = bst_free_list; f; pp = &f->next, f = f->next) {
        if (f->words == words) {
            *pp = f->next;
            uint64_t *blk = (uint64_t *)f;
            for (uint64_t i = 1; i < words; i++) blk[i] = 0;
            bst_buf b = { n, blk + 1 };
            return b;
        }
    }
    if (bst_arena_top + words > BST_ARENA_WORDS) {
        bst_buf none = { 0, 0 };
        return none;
    }
    uint64_t *blk = &bst_arena[bst_arena_top];
    bst_arena_top += words;
    blk[0] = words;
    for (uint64_t i = 1; i < words; i++) blk[i] = 0;
    bst_buf b = { n, blk + 1 };
    return b;
}
static bst_buf bst_alloc(uint64_t n) {
    bst_buf b = bst_try_alloc(n);
    if (!b.data) {
        static const char m[] = "bastio: out of memory\n";
        bst_flush();
        bst_sys(BST_SYS_WRITE, (uint64_t)m, sizeof m - 1, 0);
        bst_sys(BST_SYS_EXIT, 255, 0, 0);
    }
    return b;
}
static void bst_free(bst_buf b) {
    if (!b.data) return;
    uint64_t *blk = b.data - 1;
    bst_free_t *f = (bst_free_t *)blk;
    f->words = blk[0];
    f->next = bst_free_list;
    bst_free_list = f;
}
static void bst_print(uint64_t v) {
    char d[20]; int n = 0;
    do { d[n++] = (char)('0' + v % 10); v /= 10; } while (v);
    while (n) bst_serial_write(0, (unsigned char)d[--n]);
    bst_serial_write(0, '\n');
}
static uint64_t bst_sys_spawn(bst_buf b, uint64_t from, uint64_t to) {
    unsigned char name[64];
    uint64_t n = 0;
    for (uint64_t i = from; i < to && n < sizeof name; i++) name[n++] = (unsigned char)b.data[i];
    return bst_sys(BST_SYS_SPAWN, (uint64_t)name, n, 0);
}
static inline uint64_t bst_sys_wait(uint64_t pid) { return bst_sys(BST_SYS_WAIT, pid, 0, 0); }
static inline uint64_t bst_sys_kill(uint64_t pid) { return bst_sys(BST_SYS_KILL, pid, 0, 0); }
static inline void bst_sys_yield(void) { bst_sys(BST_SYS_YIELD, 0, 0, 0); }
static inline uint64_t bst_sys_getpid(void) { return bst_sys(BST_SYS_GETPID, 0, 0, 0); }
static inline uint64_t bst_sys_info(uint64_t k) { return bst_sys(BST_SYS_INFO, k, 0, 0); }
static inline void bst_sys_ps(void) { bst_flush(); bst_sys(BST_SYS_PS, 0, 0, 0); }
static inline void bst_sys_poweroff(void) { bst_flush(); bst_sys(BST_SYS_POWEROFF, 0, 0, 0); }
/* Calls with numbers the language does not know: the kernel defines them.
 * sys_send lends the kernel bytes 0..n of b to read; sys_recv lends all of b
 * to overwrite. Console output is flushed first so it stays in order. */
static inline uint64_t bst_sys_call(uint64_t n, uint64_t a, uint64_t b) { bst_flush(); return bst_sys(n, a, b, 0); }
static inline uint64_t bst_sys_send(uint64_t n, uint64_t a, bst_bytes b, uint64_t len) { bst_flush(); return bst_sys(n, a, (uint64_t)b.data, len); }
static inline uint64_t bst_sys_recv(uint64_t n, uint64_t a, bst_bytes *b) { bst_flush(); return bst_sys(n, a, (uint64_t)b->data, b->len); }
"#;

fn cty(t: &Type) -> String {
    match t {
        Type::U64 => "uint64_t".into(),
        Type::U8 => "uint8_t".into(),
        Type::U16 => "uint16_t".into(),
        Type::U32 => "uint32_t".into(),
        Type::I8 => "int8_t".into(),
        Type::I16 => "int16_t".into(),
        Type::I32 => "int32_t".into(),
        Type::I64 => "int64_t".into(),
        Type::Bool => "bool".into(),
        Type::Unit => "void".into(),
        Type::Buf => "bst_buf".into(),
        Type::Bytes => "bst_bytes".into(),
        Type::Host => "bst_host".into(),
        Type::Child => "bst_child".into(),
        Type::Str => "bst_str".into(),
        Type::Serial => "bst_serial".into(),
        Type::Frame => "bst_frame".into(),
        Type::PageTable => "bst_pt".into(),
        Type::Pool => "bst_pool".into(),
        Type::Mmu => "bst_mmu".into(),
        Type::Cpu => "bst_cpu".into(),
        Type::Ports => "bst_ports".into(),
        Type::PortIo => "bst_portio".into(),
        Type::MmioSpace => "bst_mmiospace".into(),
        Type::Mmio => "bst_mmio".into(),
        Type::Dma => "bst_dma".into(),
        Type::Lease => "bst_lease".into(),
        Type::Shared => "bst_frame".into(),
        Type::Dirty => "bst_frame".into(),
        Type::Struct(n) => format!("bst_s_{}", cid(n)),
        Type::Enum(n) => format!("bst_e_{}", cid(n)),
        Type::Generic(..) => unreachable!("removed by monomorphization"),
        Type::Box(t) => format!("{} *", cty(t)),
        Type::Vec(_) => "bst_vec".into(),
        // The lock word, followed by the contents (see bst_lock_acquire).
        Type::Lock(_) => "uint64_t *".into(),
        // A word on the heap, so its address stays put while it is shared.
        Type::Atomic(t) => format!("{} *", cty(t)),
        Type::Ref(t) => cty(t),
        Type::MutRef(_) => unreachable!("written by proto"),
    }
}

/// C types for the program's structs and enums. All are declared first, so a
/// box (a pointer) can name any of them; then each is defined after the types
/// it holds by value. An enum is a tag plus a union of its payloads.
fn struct_decls(p: &Program, names: &[String]) -> String {
    fn emit_one(n: &str, p: &Program, done: &mut Vec<String>, out: &mut String) {
        if done.iter().any(|d| d == n) {
            return;
        }
        done.push(n.to_string());
        let held: Vec<Type> = match p.structs.iter().find(|x| x.name == n) {
            Some(d) => d.fields.iter().map(|f| f.1.clone()).collect(),
            None => p.enums.iter().find(|x| x.name == n).unwrap().variants.iter().filter_map(|v| v.1.clone()).collect(),
        };
        for t in &held {
            if let Type::Struct(m) | Type::Enum(m) = t {
                emit_one(m, p, done, out);
            }
        }
        if let Some(d) = p.structs.iter().find(|x| x.name == n) {
            out.push_str(&format!("struct bst_s_{} {{", cid(n)));
            for (f, t) in &d.fields {
                out.push_str(&format!(" {} {};", cty(t), f));
            }
            out.push_str(" };\n");
        } else {
            let d = p.enums.iter().find(|x| x.name == n).unwrap();
            out.push_str(&format!("struct bst_e_{} {{ uint64_t tag;", cid(n)));
            if held.iter().any(|t| *t != Type::Unit) {
                out.push_str(" union {");
                for (v, t) in &d.variants {
                    if let Some(t) = t.as_ref().filter(|t| **t != Type::Unit) {
                        out.push_str(&format!(" {} {};", cty(t), v));
                    }
                }
                out.push_str(" } u;");
            }
            out.push_str(" };\n");
        }
    }
    let mut out = String::new();
    for d in p.structs.iter().filter(|d| names.contains(&d.name)) {
        out.push_str(&format!("typedef struct bst_s_{0} bst_s_{0};\n", cid(&d.name)));
    }
    for d in p.enums.iter().filter(|d| names.contains(&d.name)) {
        out.push_str(&format!("typedef struct bst_e_{0} bst_e_{0};\n", cid(&d.name)));
    }
    let mut done = Vec::new();
    for n in names {
        emit_one(n, p, &mut done, &mut out);
    }
    out
}

/// A C identifier for a struct, enum or function name. Generic instances
/// (`Pair[u64, Buf]`) are spelled with `_L`, `_C` and `_R`; plain names are
/// unchanged.
fn cid(n: &str) -> String {
    let mut s = String::new();
    for c in n.chars() {
        match c {
            '[' => s.push_str("_L"),
            ']' => s.push_str("_R"),
            ',' => s.push_str("_C"),
            ' ' => {}
            c => s.push(c),
        }
    }
    s
}

/// The C identifier part for a boxed type's helpers.
fn box_helper(t: &Type) -> String {
    t.name().chars().map(|c| if c.is_alphanumeric() { c } else { '_' }).collect()
}

fn proto(f: &FnDef) -> String {
    let params: Vec<String> = f
        .params
        .iter()
        .map(|p| match &p.ty {
            Type::MutRef(t) => format!("{} *v_{}", cty(t), p.name),
            t => format!("{} v_{}", cty(t), p.name),
        })
        .collect();
    let ps = if params.is_empty() { "void".to_string() } else { params.join(", ") };
    format!("static {} f_{}({})", cty(&f.ret), cid(&f.name), ps)
}

fn ind(n: usize) -> String {
    "    ".repeat(n)
}

impl<'a> Gen<'a> {
    fn var(&self, n: &str) -> String {
        if self.mut_params.contains(n) { format!("(*v_{})", n) } else { format!("v_{}", n) }
    }

    /// The C lvalue for a dotted place; a box on the way is dereferenced.
    fn place(&self, path: &str) -> String {
        let mut parts = path.split('.');
        let root = parts.next().unwrap();
        let mut s = self.var(root);
        let mut t = self.types[root].clone();
        for f in parts {
            while let Type::Box(i) = t {
                s = format!("(*{})", s);
                t = *i;
            }
            s = format!("{}.{}", s, f);
            t = struct_def(t.name().as_str()).unwrap().field(f).unwrap().clone();
        }
        s
    }

    /// The element type of the vector a `vec_*` call's first argument names.
    fn vec_elem(&self, a: &Expr) -> Type {
        let t = match &a.kind {
            ExprKind::MutBorrow(n) => self.place_type(n),
            _ => self.type_of(a),
        };
        let Type::Vec(el) = t else { unreachable!("checked: a Vec") };
        *el
    }

    fn place_type(&self, path: &str) -> Type {
        let mut parts = path.split('.');
        let mut t = self.types[parts.next().unwrap()].clone();
        for f in parts {
            while let Type::Box(i) = t {
                t = *i;
            }
            t = struct_def(t.name().as_str()).unwrap().field(f).unwrap().clone();
        }
        t
    }

    /// The type of a code expression (the checker has already accepted it).
    fn type_of(&self, e: &Expr) -> Type {
        match &e.kind {
            ExprKind::TypeApp(targs, inner) => match &inner.kind {
                ExprKind::Call(n, _) if n == "cast" || n == "wrap" => targs[0].clone(),
                ExprKind::Call(n, _) if n == "try_box" => crate::check::boxed_type(&targs[0]),
                _ => Type::Vec(Box::new(targs[0].clone())), // vec_new[T]()
            },
            ExprKind::Int(_) => Type::U64,
            ExprKind::Not(_) => self.int_ops.get(&e.pos).cloned().unwrap_or(Type::Bool),
            ExprKind::Bool(_) | ExprKind::Is(..) => Type::Bool,
            ExprKind::Neg(_) => self.int_ops.get(&e.pos).cloned().unwrap_or(Type::I64),
            ExprKind::Str(_) | ExprKind::Blob(_) => Type::Str,
            ExprKind::Var(n) => self.types[n].clone(),
            ExprKind::Field(b, f) => {
                let mut t = self.type_of(b);
                while let Type::Box(i) = t {
                    t = *i;
                }
                struct_def(t.name().as_str()).unwrap().field(f).unwrap().clone()
            }
            ExprKind::StructLit(n, _) => Type::Struct(n.clone()),
            ExprKind::Variant(n, ..) => Type::Enum(n.clone()),
            ExprKind::Bin(op, ..) => match op {
                BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Rem => self.int_ops[&e.pos].clone(),
                op if op.is_bitwise() => self.int_ops[&e.pos].clone(),
                _ => Type::Bool,
            },
            ExprKind::Call(n, args) if n == "box" => Type::Box(Box::new(self.type_of(&args[0]))),
            ExprKind::Call(n, args) if n == "unbox" => match self.type_of(&args[0]) {
                Type::Box(i) => *i,
                _ => unreachable!("checked"),
            },
            ExprKind::Call(n, args) if crate::check::VEC_BUILTINS.contains(&n.as_str()) => match n.as_str() {
                "vec_len" => Type::U64,
                "vec_try_reserve" => Type::Bool,
                "vec_push" | "vec_push_within" | "vec_set" | "vec_free" => Type::Unit,
                _ => self.vec_elem(&args[0]),
            },
            ExprKind::Call(n, _) if crate::check::WRAP_BUILTINS.contains(&n.as_str()) => self.int_ops[&e.pos].clone(),
            ExprKind::Call(n, args) if n == "lock_new" => Type::Lock(Box::new(self.type_of(&args[0]))),
            ExprKind::Call(n, args) if n == "atomic_new" => Type::Atomic(Box::new(self.type_of(&args[0]))),
            ExprKind::Call(n, args) if crate::check::ATOMIC_BUILTINS.contains(&n.as_str()) => match n.as_str() {
                "atomic_store" => Type::Unit,
                "atomic_cas" => Type::Bool,
                _ => match self.type_of(&args[0]) {
                    Type::Atomic(i) => *i,
                    _ => unreachable!("checked"),
                },
            },
            ExprKind::Call(n, args) if n == "lock_end" => match self.type_of(&args[0]) {
                Type::Lock(i) => *i,
                _ => unreachable!("checked"),
            },
            ExprKind::Call(n, args) if n == "locked" => match &args[1].kind {
                ExprKind::Var(f) => self.sigs[f].ret.clone(),
                _ => unreachable!("checked"),
            },
            ExprKind::Call(n, _) if n == "smp_run" => Type::Unit,
            ExprKind::Call(n, args) if n == "pt_borrow" || n == "pt_borrow_frame" => match &args[2].kind {
                ExprKind::Var(f) => self.sigs[f].ret.clone(),
                _ => unreachable!("checked"),
            },
            ExprKind::Call(n, _) => self.sigs[n].ret.clone(),
            ExprKind::MutBorrow(_) | ExprKind::Forall(..) => unreachable!("not a value"),
        }
    }

    fn stmt(&mut self, s: &Stmt, d: usize, out: &mut String) {
        match &s.kind {
            StmtKind::Let { name, ty, init, .. } => {
                let e = self.expr(init);
                self.types.insert(name.clone(), ty.clone().expect("typed by checker"));
                out.push_str(&format!("{}{} v_{} = {};\n", ind(d), cty(ty.as_ref().expect("typed by checker")), name, e));
            }
            StmtKind::Assign { name, value } => {
                let e = self.expr(value);
                out.push_str(&format!("{}{} = {};\n", ind(d), self.place(name), e));
            }
            StmtKind::If { cond, then_b, else_b } => {
                let c = self.expr(cond);
                out.push_str(&format!("{}if ({}) {{\n", ind(d), c));
                for s in then_b {
                    self.stmt(s, d + 1, out);
                }
                if else_b.is_empty() {
                    out.push_str(&format!("{}}}\n", ind(d)));
                } else {
                    out.push_str(&format!("{}}} else {{\n", ind(d)));
                    for s in else_b {
                        self.stmt(s, d + 1, out);
                    }
                    out.push_str(&format!("{}}}\n", ind(d)));
                }
            }
            StmtKind::While { cond, body, .. } => {
                let c = self.expr(cond);
                out.push_str(&format!("{}while ({}) {{\n", ind(d), c));
                for s in body {
                    self.stmt(s, d + 1, out);
                }
                out.push_str(&format!("{}}}\n", ind(d)));
            }
            StmtKind::Match { scrut, arms } => {
                // The enum comes from the scrutinee's type (a pattern may
                // leave out a generic enum's type arguments).
                let e = self.expr(scrut);
                let en = self.type_of(scrut).name();
                let d_en = enum_def(&en).unwrap();
                let m = format!("m_{}", self.tmps);
                self.tmps += 1;
                out.push_str(&format!("{}{{\n{}bst_e_{} {} = {};\n", ind(d), ind(d + 1), cid(&en), m, e));
                // The match is exhaustive (checked), so the last arm needs no test.
                for (i, a) in arms.iter().enumerate() {
                    let kw = if i == 0 { "if" } else { "} else if" };
                    let last = i + 1 == arms.len();
                    match &a.pat {
                        Pat::Variant(_, v, b, _) => {
                            let k = d_en.index(v).unwrap();
                            match (i, last) {
                                (0, true) => out.push_str(&format!("{}{{\n", ind(d + 1))),
                                (_, true) => out.push_str(&format!("{}}} else {{\n", ind(d + 1))),
                                _ => out.push_str(&format!("{}{} ({}.tag == {}) {{\n", ind(d + 1), kw, m, k)),
                            }
                            if let Some(b) = b.as_ref().filter(|b| *b != "_") {
                                let pt = d_en.variants[k].1.as_ref().unwrap();
                                self.types.insert(b.clone(), pt.clone());
                                out.push_str(&format!("{}{} v_{} = {}.u.{};\n", ind(d + 2), cty(pt), b, m, v));
                            }
                        }
                        Pat::Wild if i == 0 => out.push_str(&format!("{}{{\n", ind(d + 1))),
                        Pat::Wild => out.push_str(&format!("{}}} else {{\n", ind(d + 1))),
                    }
                    for s in &a.body {
                        self.stmt(s, d + 2, out);
                    }
                }
                if !arms.is_empty() {
                    out.push_str(&format!("{}}}\n", ind(d + 1)));
                }
                out.push_str(&format!("{}}}\n", ind(d)));
            }
            StmtKind::Return(Some(e)) => {
                let e = self.expr(e);
                out.push_str(&format!("{}return {};\n", ind(d), e));
            }
            StmtKind::Return(None) => out.push_str(&format!("{}return;\n", ind(d))),
            StmtKind::Assert(_) => {} // ghost: proved at compile time, erased
            StmtKind::Unreachable => out.push_str(&format!("{}__builtin_unreachable();\n", ind(d))),
            StmtKind::Expr(e) => {
                let e = self.expr(e);
                out.push_str(&format!("{}{};\n", ind(d), e));
            }
        }
    }

    fn expr(&mut self, e: &Expr) -> String {
        match &e.kind {
            // `cast` is proved not to change the value and `wrap` means C's
            // modular conversion, so both are a plain C cast.
            ExprKind::TypeApp(targs, inner) => match &inner.kind {
                ExprKind::Call(n, args) if n == "cast" || n == "wrap" => format!("(({})({}))", cty(&targs[0]), self.expr(&args[0])),
                // The value first, then the box; out of memory, the value
                // goes back in `Full`.
                ExprKind::Call(n, args) if n == "try_box" => {
                    let inner = targs[0].clone();
                    if !self.boxed.contains(&inner) {
                        self.boxed.push(inner.clone());
                    }
                    let Type::Enum(bn) = crate::check::boxed_type(&inner) else { unreachable!("an enum") };
                    let (c, en) = (cty(&inner), cid(&bn));
                    let (x, p, r) = (format!("tx_{}", self.tmps), format!("tp_{}", self.tmps), format!("tr_{}", self.tmps));
                    self.tmps += 1;
                    format!(
                        "({{ {c} {x} = {}; {c} *{p} = ({c} *)bst_box_try_alloc(sizeof({c})); bst_e_{en} {r}; if ({p}) {{ *{p} = {x}; {r} = (bst_e_{en}){{ .tag = 0, .u.Ok = {p} }}; }} else {{ {r} = (bst_e_{en}){{ .tag = 1, .u.Full = {x} }}; }} {r}; }})",
                        self.expr(&args[0])
                    )
                }
                _ => "((bst_vec){ 0, 0, 0 })".to_string(), // vec_new[T]()
            },
            ExprKind::Int(v) => format!("UINT64_C({})", v),
            ExprKind::Bool(b) => b.to_string(),
            ExprKind::Str(bytes) => {
                let mut lit = String::new();
                for b in bytes {
                    lit.push_str(&format!("\\x{:02x}", b));
                }
                format!("((bst_str){{ {}, (const unsigned char *)\"{}\" }})", bytes.len(), lit)
            }
            ExprKind::Blob(bytes) => {
                self.blobs.push(bytes.clone());
                format!("((bst_str){{ {}, bst_blob{} }})", bytes.len(), self.blobs.len() - 1)
            }
            ExprKind::Var(n) => self.var(n),
            ExprKind::MutBorrow(n) => {
                if self.mut_params.contains(n) { format!("v_{}", n) } else { format!("&{}", self.place(n)) }
            }
            ExprKind::Field(..) => self.place(&place(e).expect("checked: a place")),
            ExprKind::StructLit(n, fs) => {
                let xs: Vec<&Expr> = fs.iter().map(|(_, x)| x).collect();
                let (pre, vals) = self.operands(&xs, false);
                let inits: Vec<String> = fs.iter().zip(vals).map(|((f, _), v)| format!(".{} = {}", f, v)).collect();
                seq(pre, format!("((bst_s_{}){{ {} }})", cid(n), inits.join(", ")))
            }
            ExprKind::Variant(n, v, payload) => match payload {
                Some(x) => format!("((bst_e_{}){{ .tag = {}, .u.{} = {} }})", cid(n), enum_def(n).unwrap().index(v).unwrap(), v, self.expr(x)),
                None => format!("((bst_e_{}){{ .tag = {} }})", cid(n), enum_def(n).unwrap().index(v).unwrap()),
            },
            ExprKind::Is(x, _, v) => {
                let n = self.type_of(x).name();
                format!("({}.tag == {})", self.expr(x), enum_def(&n).unwrap().index(v).unwrap())
            }
            // C promotes a narrow operand to int, so `~` is cast back.
            ExprKind::Not(x) => match self.int_ops.get(&e.pos) {
                Some(t) => format!("(({})~{})", cty(t), self.expr(x)),
                None => format!("(!{})", self.expr(x)),
            },
            // A negated literal is a constant; `-x` is proved not to overflow.
            ExprKind::Neg(x) => match x.kind {
                ExprKind::Int(v) if v == 1 << 63 => "INT64_MIN".to_string(),
                ExprKind::Int(v) => format!("(-INT64_C({}))", v),
                _ => format!("(-(int64_t)({}))", self.expr(x)),
            },
            // && and || are sequenced in C already (and must stay short-circuit).
            ExprKind::Bin(op, a, b) if matches!(op, BinOp::And | BinOp::Or) => format!("({} {} {})", self.expr(a), op.text(), self.expr(b)),
            ExprKind::Bin(op, a, b) => {
                let (pre, v) = self.operands(&[a, b], false);
                // Signed operands are computed in int64_t, so a literal
                // (a uint64_t constant) cannot turn the operation unsigned.
                // The proof keeps every result in range, so nothing overflows.
                // A narrow operand is promoted to int; the proof keeps a left
                // shift inside the type, and the cast brings the type back.
                if op.is_bitwise() {
                    return seq(pre, format!("(({})({} {} {}))", cty(&self.int_ops[&e.pos]), v[0], op.text(), v[1]));
                }
                if self.int_ops.get(&e.pos).map_or(false, |t| t.is_signed()) {
                    return seq(pre, format!("((int64_t)({}) {} (int64_t)({}))", v[0], op.text(), v[1]));
                }
                seq(pre, format!("({} {} {})", v[0], op.text(), v[1]))
            }
            ExprKind::Forall(..) => unreachable!("specification only"),
            ExprKind::Call(name, args) if crate::check::VEC_BUILTINS.contains(&name.as_str()) => {
                let el = self.vec_elem(&args[0]);
                if !self.vecs.contains(&el) {
                    self.vecs.push(el.clone());
                }
                let (pre, a) = self.operands(&args.iter().collect::<Vec<_>>(), true);
                seq(pre, if name == "vec_len" {
                    format!("{}.len", a[0])
                } else {
                    format!("bst_{}_{}({})", name, box_helper(&el), a.join(", "))
                })
            }
            ExprKind::Call(name, args) if name == "box" || name == "unbox" => {
                let t = self.type_of(&args[0]);
                let inner = if name == "box" { t } else { let Type::Box(i) = t else { unreachable!("checked") }; *i };
                if !self.boxed.contains(&inner) {
                    self.boxed.push(inner.clone());
                }
                if name == "unbox" {
                    return format!("bst_unbox_{}({})", box_helper(&inner), self.expr(&args[0]));
                }
                // Allocate the box before evaluating its contents, so a
                // recursive structure is laid out parent first (preorder),
                // the order a traversal reads it in. Allocation has no
                // observable effect, so moving it earlier changes nothing else.
                let c = cty(&inner);
                let p = format!("bp_{}", self.tmps);
                self.tmps += 1;
                format!("({{ {c} *{p} = ({c} *)bst_box_alloc(sizeof({c})); *{p} = {}; {p}; }})", self.expr(&args[0]))
            }
            // Computed in uint64_t, where C's unsigned arithmetic is modular
            // (narrower operands would be promoted to a signed int).
            ExprKind::Call(name, args) if crate::check::WRAP_BUILTINS.contains(&name.as_str()) => {
                let op = match name.as_str() { "wrap_add" => "+", "wrap_sub" => "-", _ => "*" };
                format!("(({})((uint64_t)({}) {} (uint64_t)({})))", cty(&self.int_ops[&e.pos]), self.expr(&args[0]), op, self.expr(&args[1]))
            }
            ExprKind::Call(name, args) if name == "lock_new" || name == "lock_end" => {
                let (l, c) = (format!("lk_{}", self.tmps), format!("lv_{}", self.tmps));
                self.tmps += 1;
                if name == "lock_new" {
                    let t = cty(&self.type_of(&args[0]));
                    // Like a box: allocated first, then filled.
                    format!("({{ uint64_t *{l} = (uint64_t *)bst_box_alloc(8 + sizeof({t})); *{l} = 0; *({t} *)({l} + 1) = {}; {l}; }})", self.expr(&args[0]))
                } else {
                    let Type::Lock(inner) = self.type_of(&args[0]) else { unreachable!("checked") };
                    let t = cty(&inner);
                    format!("({{ uint64_t *{l} = {}; {t} {c} = *({t} *)({l} + 1); bst_box_free({l}, 8 + sizeof({t})); {c}; }})", self.expr(&args[0]))
                }
            }
            ExprKind::Call(name, args) if crate::check::ATOMIC_BUILTINS.contains(&name.as_str()) => {
                // Every access is sequentially consistent (docs/concurrency.md).
                let k = self.tmps;
                self.tmps += 1;
                if name == "atomic_new" {
                    let t = cty(&self.type_of(&args[0]));
                    return format!("({{ {t} *at_{k} = ({t} *)bst_box_alloc(sizeof({t})); *at_{k} = {}; at_{k}; }})", self.expr(&args[0]));
                }
                let Type::Atomic(inner) = self.type_of(&args[0]) else { unreachable!("checked") };
                let t = cty(&inner);
                let a = self.expr(&args[0]);
                const SC: &str = "__ATOMIC_SEQ_CST";
                match name.as_str() {
                    "atomic_end" => format!("({{ {t} *at_{k} = {a}; {t} av_{k} = *at_{k}; bst_box_free(at_{k}, sizeof({t})); av_{k}; }})"),
                    "atomic_load" => format!("({{ {t} av_{k}; __atomic_load({a}, &av_{k}, {SC}); av_{k}; }})"),
                    "atomic_store" => format!("({{ {t} *at_{k} = {a}; {t} av_{k} = {}; __atomic_store(at_{k}, &av_{k}, {SC}); }})", self.expr(&args[1])),
                    "atomic_swap" => format!("({{ {t} *at_{k} = {a}; {t} av_{k} = {}, ao_{k}; __atomic_exchange(at_{k}, &av_{k}, &ao_{k}, {SC}); ao_{k}; }})", self.expr(&args[1])),
                    "atomic_cas" => {
                        let (x, y) = (self.expr(&args[1]), self.expr(&args[2]));
                        format!("({{ {t} *at_{k} = {a}; {t} ae_{k} = {x}, av_{k} = {y}; (bool)__atomic_compare_exchange(at_{k}, &ae_{k}, &av_{k}, 0, {SC}, {SC}); }})")
                    }
                    _ => format!("({{ {t} *at_{k} = {a}; {t} av_{k} = {}; __atomic_fetch_add(at_{k}, av_{k}, {SC}); }})", self.expr(&args[1])),
                }
            }
            ExprKind::Call(name, args) if name == "locked" => {
                let Type::Lock(inner) = self.type_of(&args[0]) else { unreachable!("checked") };
                let ExprKind::Var(f) = &args[1].kind else { unreachable!("checked") };
                let sig = self.sigs[f].clone();
                let k = self.tmps;
                self.tmps += 1;
                // The arguments are evaluated before the lock is taken.
                let mut pre = format!("uint64_t *lk_{k} = {};", self.expr(&args[0]));
                let mut call = vec![format!("({} *)(lk_{k} + 1)", cty(&inner))];
                for (j, (pt, a)) in sig.params[1..].iter().zip(&args[2..]).enumerate() {
                    let ct = match pt {
                        Type::MutRef(t) => format!("{} *", cty(t)),
                        t => cty(t),
                    };
                    pre.push_str(&format!(" {ct} la_{k}_{j} = {};", self.expr(a)));
                    call.push(format!("la_{k}_{j}"));
                }
                let call = format!("f_{}({})", cid(f), call.join(", "));
                if sig.ret == Type::Unit {
                    format!("({{ {pre} bst_lock_acquire(lk_{k}); {call}; bst_lock_release(lk_{k}); }})")
                } else {
                    format!("({{ {pre} bst_lock_acquire(lk_{k}); {} lr_{k} = {call}; bst_lock_release(lk_{k}); lr_{k}; }})", cty(&sig.ret))
                }
            }
            ExprKind::Call(name, args) if name == "pt_borrow" || name == "pt_borrow_frame" => {
                let ExprKind::Var(f) = &args[2].kind else { unreachable!("checked") };
                let sig = self.sigs[f].clone();
                let k = self.tmps;
                self.tmps += 1;
                // The child is read from the entry into a local, which `f`
                // may change only in its contents (proved), so nothing is
                // written back.
                let mut pre = format!("bst_pt *pt_{k} = {}; uint64_t pi_{k} = {};", self.expr(&args[0]), self.expr(&args[1]));
                let mut call = vec![format!("&pc_{k}")];
                for (j, (pt, a)) in sig.params[1..].iter().zip(&args[3..]).enumerate() {
                    let ct = match pt {
                        Type::MutRef(t) => format!("{} *", cty(t)),
                        t => cty(t),
                    };
                    pre.push_str(&format!(" {ct} pa_{k}_{j} = {};", self.expr(a)));
                    call.push(format!("pa_{k}_{j}"));
                }
                pre.push_str(&format!(" uint64_t pc_{k} = bst_pt_child(*pt_{k}, pi_{k});"));
                format!("({{ {pre} f_{}({}); }})", cid(f), call.join(", "))
            }
            ExprKind::Call(name, args) if name == "smp_run" => {
                let ExprKind::Var(f) = &args[0].kind else { unreachable!("checked") };
                let sig = self.sigs[f].clone();
                let k = self.smps.len();
                // Shared arguments go in a block every processor reads; each
                // processor's own Cpu and Mmu are made where it runs.
                let mut fields = String::new();
                let mut inits = Vec::new();
                let (mut here, mut there) = (Vec::new(), Vec::new());
                for (j, (pt, a)) in sig.params.iter().zip(&args[1..]).enumerate() {
                    match pt {
                        Type::MutRef(t) => {
                            here.push(self.expr(a));
                            there.push(if **t == Type::Cpu { "&cpu" } else { "&mmu" }.to_string());
                        }
                        t => {
                            fields.push_str(&format!(" {} a{};", cty(t), j));
                            inits.push(format!(".a{} = {}", j, self.expr(a)));
                            here.push(format!("sa_{k}.a{j}"));
                            there.push(format!("a->a{j}"));
                        }
                    }
                }
                if fields.is_empty() {
                    fields.push_str(" uint64_t unused;");
                }
                self.smps.push(format!(
                    "struct bst_smp_{k} {{{fields} }};\nstatic void bst_smp_thunk_{k}(void *p) {{ struct bst_smp_{k} *a = p; bst_cpu cpu = 0; bst_mmu mmu = 0; (void)a; (void)cpu; (void)mmu; f_{}({}); bst_mmu_settle(); }}\n",
                    cid(f),
                    there.join(", ")
                ));
                format!(
                    "({{ struct bst_smp_{k} sa_{k} = {{ {} }}; bst_platform_smp_start(bst_smp_thunk_{k}, &sa_{k}); f_{}({}); bst_mmu_settle(); bst_platform_smp_join(); }})",
                    inits.join(", "),
                    cid(f),
                    here.join(", ")
                )
            }
            ExprKind::Call(name, args) => {
                let (pre, a) = self.operands(&args.iter().collect::<Vec<_>>(), true);
                seq(pre, match name.as_str() {
                    "len" => format!("{}.len", a[0]),
                    "get" => format!("{}.data[{}]", a[0], a[1]),
                    "slen" => format!("{}.len", a[0]),
                    "sget" => format!("((uint64_t){}.data[{}])", a[0], a[1]),
                    "blen" => format!("{}.len", a[0]),
                    "bget" => format!("((uint64_t){}.data[{}])", a[0], a[1]),
                    n if crate::check::is_builtin(n) => format!("bst_{}({})", name, a.join(", ")),
                    _ => format!("f_{}({})", cid(name), a.join(", ")),
                })
            }
        }
    }

    /// Emits the operands of a call, binary operator or struct literal so
    /// they run in the order the verifier assumes. C leaves that order
    /// unspecified, so when any operand has a side effect, each one is
    /// evaluated into a temporary first (the returned prefix). For a call
    /// (`call`), the verifier reads scalars and computed values left to
    /// right, then the linear places and `&mut` borrows (plain reads with no
    /// effect), so those stay inline and are read after every temporary.
    /// Without side effects the order cannot matter and nothing changes.
    fn operands(&mut self, xs: &[&Expr], call: bool) -> (String, Vec<String>) {
        let late = |cg: &Self, x: &Expr| {
            call && match &x.kind {
                ExprKind::MutBorrow(_) => true,
                ExprKind::Var(_) | ExprKind::Field(..) => !matches!(cg.type_of(x).base(), Type::U64 | Type::Bool | Type::Str),
                _ => false,
            }
        };
        if !xs.iter().any(|x| has_effect(x)) {
            return (String::new(), xs.iter().map(|x| self.expr(x)).collect());
        }
        let mut pre = String::new();
        let mut vals = vec![String::new(); xs.len()];
        for (i, x) in xs.iter().enumerate() {
            if !late(self, x) {
                let t = format!("o_{}", self.tmps);
                self.tmps += 1;
                pre.push_str(&format!("__auto_type {} = {}; ", t, self.expr(x)));
                vals[i] = t;
            }
        }
        for (i, x) in xs.iter().enumerate() {
            if late(self, x) {
                vals[i] = self.expr(x);
            }
        }
        (pre, vals)
    }
}

/// `e` after the statements in `pre`, as one C expression (a GNU statement
/// expression when there are any).
fn seq(pre: String, e: String) -> String {
    if pre.is_empty() { e } else { format!("({{ {}{}; }})", pre, e) }
}

/// Whether evaluating `e` may have a side effect: any call other than the
/// read-only accessors.
fn has_effect(e: &Expr) -> bool {
    match &e.kind {
        ExprKind::Call(n, args) => {
            !matches!(n.as_str(), "len" | "get" | "slen" | "sget" | "blen" | "bget" | "vec_len") || args.iter().any(has_effect)
        }
        ExprKind::StructLit(_, fs) => fs.iter().any(|(_, x)| has_effect(x)),
        ExprKind::Variant(_, _, p) => p.as_deref().map_or(false, has_effect),
        ExprKind::Is(x, ..) | ExprKind::Not(x) | ExprKind::Neg(x) | ExprKind::TypeApp(_, x) => has_effect(x),
        ExprKind::Bin(_, a, b) => has_effect(a) || has_effect(b),
        _ => false,
    }
}

/// The full prelude for a target (the page and CPU parts are spliced in here
/// so each piece above stays readable on its own).
/// Each part is named, so `--trusted-base` can list them.
pub fn prelude_parts(target: Target) -> Vec<(&'static str, &'static str)> {
    match target {
        Target::Hosted => vec![
            // POSIX for the child-process functions; set before any header.
            ("posix", "#define _POSIX_C_SOURCE 200809L\n"),
            ("common", PRELUDE_COMMON),
            ("hosted", PRELUDE_HOSTED),
            ("bytes", PRELUDE_BYTES),
            ("pt_hook_hosted", "#define BST_PT_NEW_HOOK (void)level;\nstatic inline void bst_mmu_settle_on(uint64_t t) { (void)t; }\n"),
            ("pages", PRELUDE_PAGES),
            ("child", PRELUDE_CHILD),
            ("ports", PRELUDE_PORTS),
            ("ports_hosted", PRELUDE_PORTS_HOSTED),
            ("mmio", PRELUDE_MMIO),
            ("mmio_hosted", PRELUDE_MMIO_HOSTED),
            ("dma", PRELUDE_DMA),
        ],
        Target::Kernel => vec![
            ("common", PRELUDE_COMMON),
            ("kernel", PRELUDE_KERNEL),
            ("bytes_arena", PRELUDE_BYTES_ARENA),
            ("bytes", PRELUDE_BYTES),
            ("pages", PRELUDE_PAGES),
            ("kernel_cpu", PRELUDE_KERNEL_CPU),
            ("ports", PRELUDE_PORTS),
            ("ports_kernel", PRELUDE_PORTS_KERNEL),
            ("mmio", PRELUDE_MMIO),
            ("mmio_kernel", PRELUDE_MMIO_KERNEL),
            ("dma", PRELUDE_DMA),
        ],
        Target::User => vec![("common", PRELUDE_COMMON), ("user", PRELUDE_USER), ("bytes_arena", PRELUDE_BYTES_ARENA), ("bytes", PRELUDE_BYTES)],
    }
}

/// The hand-written trusted base, listed and counted (ROADMAP invariant 3):
/// every prelude part with its count of non-blank lines, the parts each
/// target links, and every builtin with where it is available. The output
/// is checked into `tests/trusted_base.txt`, so any growth shows up in a
/// diff for review.
pub fn trusted_base() -> String {
    let mut out = String::from("# The trusted base of bastioc0 (ROADMAP invariant 3). Regenerate with\n# `bastioc0 --trusted-base > tests/trusted_base.txt` and review the diff.\n");
    let lines = |s: &str| s.lines().filter(|l| !l.trim().is_empty()).count();
    let mut seen: Vec<&str> = Vec::new();
    for (tn, t) in [("hosted", Target::Hosted), ("kernel", Target::Kernel), ("user", Target::User)] {
        let parts = prelude_parts(t);
        let total: usize = parts.iter().map(|p| lines(p.1)).sum();
        out.push_str(&format!("target {}: {} prelude lines ({})\n", tn, total, parts.iter().map(|p| p.0).collect::<Vec<_>>().join(" ")));
        for (n, s) in parts {
            if !seen.contains(&n) {
                seen.push(n);
                out.push_str(&format!("  prelude {}: {} lines\n", n, lines(s)));
            }
        }
    }
    out.push_str(&format!("native backend (--backend native, hosted): {} runtime lines of assembly\n", lines(crate::x86::RUNTIME)));
    for (name, avail) in crate::check::builtin_list() {
        out.push_str(&format!("builtin {} ({})\n", name, avail));
    }
    for a in EXPORT_ASSUMPTIONS {
        out.push_str(&format!("export assumes {}\n", a));
    }
    for l in COUNT_FACTS {
        out.push_str(&format!("lemma vcount: {}\n", l));
    }
    out.push_str("definition bdec: bdec(b, f, t) is 0 when t <= f, else 10 * bdec(b, f, t - 1) + (bget(b, t - 1) - 48)\n");
    out.push_str("definition bhex: bhex(b, f, t) is 0 when t <= f, else 16 * bhex(b, f, t - 1) + the value of the hex digit bget(b, t - 1) (0-9, a-f, A-F)\n");
    out.push_str("definition has_bit: has_bit(x, i) is bit i of x for i < 64 and false otherwise; no bit of 0 is set, bits 0 to w - 1 of 2^w - 1 are, and each of & | ^ ! << >> and a low mask sets bit j of its result from bits of its operands as binary arithmetic does\n");
    out
}

/// What the verifier assumes about `vcount` (COUNT_LEMMAS and `count_step`
/// in verify.rs), in words: theorems about finite sequences, proved by
/// induction outside the solver.
const COUNT_FACTS: [&str; 5] = [
    "a count is between 0 and the length",
    "an element at an index below the length is counted at least once",
    "a value counted at least once is the element at some index below the length",
    "vec_push of y adds one to the count of y; vec_pop takes one from the count of the last element",
    "vec_set and vec_swap of y at i take one from the count of the element at i and add one to the count of y",
];

/// What the proofs of an `export fn` assume about its C caller. Nothing
/// checks these at run time; the header states them (HEADER_NOTES).
const EXPORT_ASSUMPTIONS: [&str; 4] = [
    "a `&Bytes` parameter's pointer is readable for its length, and nothing writes the bytes during the call",
    "a `&mut Bytes` parameter's pointer is readable and writable for its length, overlaps no other buffer argument, and nothing else uses it during the call",
    "a `&Bytes` or `&mut Bytes` parameter's length is at most 2^60 (follows from the first two: no x86-64 address space is that large)",
    "every argument is a valid value of its C type (a `bool` is 0 or 1)",
];
