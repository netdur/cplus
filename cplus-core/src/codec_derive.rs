//! Zero-syntax-change derive synthesis for `stdlib/codec`'s `Encode`, `Decode`,
//! and `Schema` interfaces (Track 2 — `plans/plan.codec-schema.md`).
//!
//! Runs inside `lower::expand_derives` before `GuardLet`/named-arg lowering,
//! sema, borrowck, monomorphize, and codegen. Empty `impl Target: codec::Encode {}`,
//! `Decode {}`, or `Schema {}` blocks on any `struct` or `enum` are populated
//! with plain C+ AST using the resolved types discovered directly from the
//! `#[lang("encode" | "decode" | "schema")]` interface declarations.

use crate::ast::*;
use crate::lexer::{NumSuffix, Span};
use std::collections::HashMap;

/// Resolved codec environment gathered in one read-only scan of `Program`.
pub(crate) struct CodecEnv {
    pub encode_iface: Option<String>,
    pub decode_iface: Option<String>,
    pub schema_iface: Option<String>,
    pub encoder_ty: Option<Type>,
    pub decoder_ty: Option<Type>,
    pub schema_builder_ty: Option<Type>,
    pub status_ty: Option<Type>,
    pub status_name: String,
    pub result_name: String,
    pub decode_err_ty: Option<Type>,
    pub codec_prefix: String,
    pub lang_string: Option<String>,
    pub lang_option: Option<String>,
    pub lang_vec: Option<String>,
    pub lang_string_map: Option<String>,
    pub structs: HashMap<String, StructDecl>,
    pub enums: HashMap<String, EnumDecl>,
}

impl CodecEnv {
    pub(crate) fn collect(prog: &Program) -> Self {
        let mut env = Self {
            encode_iface: None,
            decode_iface: None,
            schema_iface: None,
            encoder_ty: None,
            decoder_ty: None,
            schema_builder_ty: None,
            status_ty: None,
            status_name: String::new(),
            result_name: String::new(),
            decode_err_ty: None,
            codec_prefix: String::new(),
            lang_string: None,
            lang_option: None,
            lang_vec: None,
            lang_string_map: None,
            structs: HashMap::new(),
            enums: HashMap::new(),
        };

        for item in &prog.items {
            match &item.kind {
                ItemKind::Struct(s) => {
                    env.structs.insert(s.name.name.clone(), s.clone());
                    match lang_tag(&s.attributes) {
                        Some("string") => env.lang_string = Some(s.name.name.clone()),
                        Some("vec") => env.lang_vec = Some(s.name.name.clone()),
                        Some("string_map") => env.lang_string_map = Some(s.name.name.clone()),
                        _ => {}
                    }
                }
                ItemKind::Enum(e) => {
                    env.enums.insert(e.name.name.clone(), e.clone());
                    if lang_tag(&e.attributes) == Some("option") {
                        env.lang_option = Some(e.name.name.clone());
                    }
                }
                ItemKind::Interface(i) => match lang_tag(&i.attributes) {
                    Some("encode") => {
                        env.encode_iface = Some(i.name.name.clone());
                        env.codec_prefix = module_prefix(&i.name.name);
                        if let Some(m) = i.methods.iter().find(|m| m.name.name == "encode") {
                            if let Some(p) = m.params.first() {
                                env.encoder_ty = Some(p.ty.clone());
                            }
                            if let Some(rt) = &m.return_type {
                                env.status_ty = Some(rt.clone());
                                if let TypeKind::Path(sn) = &rt.kind {
                                    env.status_name = sn.clone();
                                }
                            }
                        }
                    }
                    Some("decode") => {
                        env.decode_iface = Some(i.name.name.clone());
                        if env.codec_prefix.is_empty() {
                            env.codec_prefix = module_prefix(&i.name.name);
                        }
                        if let Some(m) = i.methods.iter().find(|m| m.name.name == "decode") {
                            if let Some(p) = m.params.first() {
                                env.decoder_ty = Some(p.ty.clone());
                            }
                            if let Some(rt) = &m.return_type {
                                if let TypeKind::Generic { name, args } = &rt.kind {
                                    env.result_name = name.clone();
                                    if args.len() == 2 {
                                        env.decode_err_ty = Some(args[1].clone());
                                    }
                                }
                            }
                        }
                    }
                    Some("schema") => {
                        env.schema_iface = Some(i.name.name.clone());
                        if env.codec_prefix.is_empty() {
                            env.codec_prefix = module_prefix(&i.name.name);
                        }
                        if let Some(m) = i.methods.iter().find(|m| m.name.name == "schema") {
                            if let Some(p) = m.params.first() {
                                env.schema_builder_ty = Some(p.ty.clone());
                            }
                        }
                    }
                    _ => {}
                },
                _ => {}
            }
        }
        env
    }

    pub(crate) fn is_codec_iface(&self, name: &str) -> Option<CodecKind> {
        if self.encode_iface.as_deref() == Some(name) {
            return Some(CodecKind::Encode);
        }
        if self.decode_iface.as_deref() == Some(name) {
            return Some(CodecKind::Decode);
        }
        if self.schema_iface.as_deref() == Some(name) {
            return Some(CodecKind::Schema);
        }
        None
    }

    fn codec_sym(&self, leaf: &str) -> String {
        format!("{}{}", self.codec_prefix, leaf)
    }

    fn is_text_ty(&self, ty: &Type) -> bool {
        matches!(&ty.kind, TypeKind::Path(p) if self.lang_string.as_deref() == Some(p.as_str()))
    }

    fn option_inner<'a>(&self, ty: &'a Type) -> Option<&'a Type> {
        let opt = self.lang_option.as_deref()?;
        if let TypeKind::Generic { name, args } = &ty.kind {
            if name == opt && args.len() == 1 {
                return Some(&args[0]);
            }
        }
        None
    }

    fn vec_inner<'a>(&self, ty: &'a Type) -> Option<&'a Type> {
        let vec = self.lang_vec.as_deref()?;
        if let TypeKind::Generic { name, args } = &ty.kind {
            if name == vec && args.len() == 1 {
                return Some(&args[0]);
            }
        }
        None
    }

    fn string_map_inner<'a>(&self, ty: &'a Type) -> Option<&'a Type> {
        let sm = self.lang_string_map.as_deref()?;
        if let TypeKind::Generic { name, args } = &ty.kind {
            if name == sm && args.len() == 1 {
                return Some(&args[0]);
            }
        }
        None
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum CodecKind {
    Encode,
    Decode,
    Schema,
}

fn lang_tag(attrs: &[Attribute]) -> Option<&str> {
    for a in attrs {
        if a.path.name == "lang" {
            if let Some(AttrArg::Str(s, _)) = a.args.first() {
                return Some(s.as_str());
            }
        }
    }
    None
}

fn attr_str<'a>(attrs: &'a [Attribute], name: &str) -> Option<&'a str> {
    for a in attrs {
        if a.path.name == name {
            if let Some(AttrArg::Str(s, _)) = a.args.first() {
                return Some(s.as_str());
            }
        }
    }
    None
}

fn attr_flag(attrs: &[Attribute], name: &str) -> bool {
    attrs.iter().any(|a| a.path.name == name)
}

fn module_prefix(qualified: &str) -> String {
    match qualified.rfind('.') {
        Some(idx) => qualified[..=idx].to_string(),
        None => String::new(),
    }
}

fn leaf_name(qualified: &str) -> &str {
    qualified.rsplit('.').next().unwrap_or(qualified)
}

fn is_signed_int(name: &str) -> bool {
    matches!(name, "i8" | "i16" | "i32" | "i64" | "isize")
}

fn is_unsigned_int(name: &str) -> bool {
    matches!(name, "u8" | "u16" | "u32" | "u64" | "usize")
}

fn is_float(name: &str) -> bool {
    matches!(name, "f32" | "f64")
}

// ───────────────────── AST builders ─────────────────────

struct Builder<'a> {
    env: &'a CodecEnv,
    span: Span,
    next_id: usize,
    errors: Vec<(String, Span)>,
}

impl<'a> Builder<'a> {
    fn new(env: &'a CodecEnv, span: Span) -> Self {
        Self {
            env,
            span,
            next_id: 0,
            errors: Vec::new(),
        }
    }

    fn fresh(&mut self, prefix: &str) -> String {
        let id = self.next_id;
        self.next_id += 1;
        format!("__c_{prefix}_{id}")
    }

    fn err(&mut self, msg: String) {
        self.errors.push((msg, self.span));
    }

    fn id(&self, s: &str) -> Ident {
        Ident {
            name: s.to_string(),
            span: self.span,
        }
    }

    fn ex(&self, kind: ExprKind) -> Expr {
        // Mint a unique synthetic span per synthesized expression so span-keyed
        // compiler side tables (e.g. `MonoInfo::call_monos`,
        // `assoc_free_fn_dispatches`) never collide between distinct calls inside
        // the same derived method body. High-bit `file` ids fall back cleanly in
        // `lexer::interned_file` while preserving the impl's source offsets.
        static NEXT_SYNTH_SPAN_FILE: std::sync::atomic::AtomicU32 =
            std::sync::atomic::AtomicU32::new(0x8000_0001);
        let synth_file =
            NEXT_SYNTH_SPAN_FILE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Expr {
            kind,
            span: Span::in_file(synth_file, self.span.start, self.span.end),
        }
    }

    fn ident(&self, s: &str) -> Expr {
        self.ex(ExprKind::Ident(s.to_string()))
    }

    fn str_lit(&self, s: &str) -> Expr {
        self.ex(ExprKind::StrLit(s.to_string()))
    }

    fn bool_lit(&self, b: bool) -> Expr {
        self.ex(ExprKind::BoolLit(b))
    }

    fn usize_lit(&self, n: usize) -> Expr {
        self.ex(ExprKind::Cast {
            expr: Box::new(self.ex(ExprKind::IntLit(n as u64, NumSuffix::None))),
            ty: self.path_ty("usize"),
        })
    }

    fn path_ty(&self, name: &str) -> Type {
        Type {
            kind: TypeKind::Path(name.to_string()),
            span: self.span,
        }
    }

    fn generic_ty(&self, name: &str, args: Vec<Type>) -> Type {
        Type {
            kind: TypeKind::Generic {
                name: name.to_string(),
                args,
            },
            span: self.span,
        }
    }

    fn path2(&self, a: &str, b: &str) -> Expr {
        self.ex(ExprKind::Path {
            segments: vec![self.id(a), self.id(b)],
        })
    }

    fn field(&self, recv: Expr, name: &str) -> Expr {
        self.ex(ExprKind::Field {
            receiver: Box::new(recv),
            name: self.id(name),
        })
    }

    fn mcall(&self, recv: Expr, method: &str, args: Vec<Expr>) -> Expr {
        let arg_labels = vec![None; args.len()];
        self.ex(ExprKind::Call {
            callee: Box::new(self.field(recv, method)),
            args,
            arg_labels,
            type_args: Vec::new(),
        })
    }

    fn fcall(&self, fn_name: &str, type_args: Vec<Type>, args: Vec<Expr>) -> Expr {
        let arg_labels = vec![None; args.len()];
        self.ex(ExprKind::Call {
            callee: Box::new(self.ident(fn_name)),
            args,
            arg_labels,
            type_args,
        })
    }

    fn assoc_call(&self, ty_name: &str, method: &str, args: Vec<Expr>) -> Expr {
        let arg_labels = vec![None; args.len()];
        self.ex(ExprKind::Call {
            callee: Box::new(self.path2(ty_name, method)),
            args,
            arg_labels,
            type_args: Vec::new(),
        })
    }

    fn generic_assoc_call(
        &self,
        ty_name: &str,
        type_args: Vec<Type>,
        method: &str,
        args: Vec<Expr>,
    ) -> Expr {
        self.ex(ExprKind::GenericEnumCall {
            enum_name: self.id(ty_name),
            type_args,
            variant: self.id(method),
            method_type_args: Vec::new(),
            args,
        })
    }

    fn binary(&self, op: BinOp, lhs: Expr, rhs: Expr) -> Expr {
        self.ex(ExprKind::Binary {
            op,
            lhs: Box::new(lhs),
            rhs: Box::new(rhs),
        })
    }

    fn cast(&self, expr: Expr, ty: Type) -> Expr {
        self.ex(ExprKind::Cast {
            expr: Box::new(expr),
            ty,
        })
    }

    fn block(&self, stmts: Vec<Stmt>) -> Block {
        Block {
            stmts,
            tail: None,
            span: self.span,
        }
    }

    fn stmt_let(&self, mutable: bool, name: &str, ty: Option<Type>, init: Expr) -> Stmt {
        Stmt {
            kind: StmtKind::Let {
                mutable,
                name: self.id(name),
                ty,
                init: Some(init),
            },
            span: self.span,
        }
    }

    fn stmt_expr(&self, e: Expr) -> Stmt {
        Stmt {
            kind: StmtKind::Expr(e),
            span: self.span,
        }
    }

    fn stmt_return(&self, e: Option<Expr>) -> Stmt {
        Stmt {
            kind: StmtKind::Return(e),
            span: self.span,
        }
    }

    fn stmt_assign(&self, target: &str, value: Expr) -> Stmt {
        self.stmt_expr(self.ex(ExprKind::Assign {
            op: AssignOp::Assign,
            target: Box::new(self.ident(target)),
            value: Box::new(value),
        }))
    }

    fn status_ok(&self) -> Expr {
        self.path2(&self.env.status_name, "Ok")
    }

    fn check_status_stmts(&mut self, call: Expr, stmts: &mut Vec<Stmt>) {
        let st = self.fresh("st");
        stmts.push(self.stmt_let(false, &st, self.env.status_ty.clone(), call));
        let cond = self.binary(BinOp::Ne, self.ident(&st), self.status_ok());
        stmts.push(self.stmt_expr(self.ex(ExprKind::If {
            cond: Box::new(cond),
            then: self.block(vec![self.stmt_return(Some(self.ident(&st)))]),
            else_branch: None,
        })));
    }

    fn result_ok(&self, ok_ty: Type, val: Expr) -> Expr {
        let err_ty = self.env.decode_err_ty.clone().unwrap();
        self.generic_assoc_call(&self.env.result_name, vec![ok_ty, err_ty], "Ok", vec![val])
    }

    fn result_err(&self, ok_ty: Type, err: Expr) -> Expr {
        let err_ty = self.env.decode_err_ty.clone().unwrap();
        self.generic_assoc_call(&self.env.result_name, vec![ok_ty, err_ty], "Err", vec![err])
    }

    fn opt_some(&self, inner: Type, val: Expr) -> Expr {
        let opt = self.env.lang_option.as_deref().unwrap();
        self.generic_assoc_call(opt, vec![inner], "Some", vec![val])
    }

    fn opt_none(&self, inner: Type) -> Expr {
        let opt = self.env.lang_option.as_deref().unwrap();
        self.generic_assoc_call(opt, vec![inner], "None", Vec::new())
    }

    fn pat_variant(&self, enum_name: &str, variant: &str, payload: Vec<Pattern>) -> Pattern {
        Pattern {
            kind: PatternKind::Variant {
                enum_name: self.id(enum_name),
                type_args: Vec::new(),
                variant_name: self.id(variant),
                payload,
            },
            span: self.span,
        }
    }

    fn pat_bind(&self, name: &str) -> Pattern {
        Pattern {
            kind: PatternKind::Binding(self.id(name)),
            span: self.span,
        }
    }

    fn decode_error_expr(&self, code_variant: &str, msg: &str, path: &str) -> Expr {
        let err_ty = self.env.codec_sym("DecodeError");
        let code_ty = self.env.codec_sym("DecodeErrorCode");
        self.assoc_call(
            &err_ty,
            "new",
            vec![
                self.path2(&code_ty, code_variant),
                self.str_lit(msg),
                self.str_lit(path),
            ],
        )
    }

    /// `guard let Result::Ok(bind) = expr else Result::Err(_e) { return Result::Err(err_wrap); };`
    fn guard_ok(
        &mut self,
        expr: Expr,
        bind: Option<&str>,
        ret_ok_ty: &Type,
        path_seg: Option<&str>,
        stmts: &mut Vec<Stmt>,
    ) {
        let err_var = self.fresh("err");
        let ok_pat = match bind {
            Some(b) => self.pat_bind(b),
            None => {
                let dummy = self.fresh("ok");
                self.pat_bind(&dummy)
            }
        };
        let err_expr = match path_seg {
            Some(seg) => self.mcall(self.ident(&err_var), "with_path", vec![self.str_lit(seg)]),
            None => self.ident(&err_var),
        };
        stmts.push(Stmt {
            kind: StmtKind::GuardLet {
                pattern: self.pat_variant(&self.env.result_name, "Ok", vec![ok_pat]),
                scrutinee: expr,
                complement: Some(self.pat_variant(
                    &self.env.result_name,
                    "Err",
                    vec![self.pat_bind(&err_var)],
                )),
                else_body: self.block(vec![
                    self.stmt_return(Some(self.result_err(ret_ok_ty.clone(), err_expr))),
                ]),
                mutable: false,
            },
            span: self.span,
        });
    }

    // ───────────────────── recursive value encode ─────────────────────

    fn emit_encode_val(
        &mut self,
        val: Expr,
        ty: &Type,
        owner_name: &str,
        field_label: &str,
        stmts: &mut Vec<Stmt>,
    ) {
        if self.env.is_text_ty(ty) {
            let call = self.mcall(
                self.ident("encoder"),
                "write_str",
                vec![self.mcall(val, "view", Vec::new())],
            );
            self.check_status_stmts(call, stmts);
            return;
        }
        if let Some(inner) = self.env.option_inner(ty) {
            let opt = self.env.lang_option.clone().unwrap();
            let vname = self.fresh("optv");
            let mut some_stmts = Vec::new();
            self.emit_encode_val(self.ident(&vname), inner, owner_name, field_label, &mut some_stmts);
            let mut none_stmts = Vec::new();
            let ncall = self.mcall(self.ident("encoder"), "write_null", Vec::new());
            self.check_status_stmts(ncall, &mut none_stmts);
            let m = self.ex(ExprKind::Match {
                scrutinee: Box::new(val),
                arms: vec![
                    MatchArm {
                        pattern: self.pat_variant(&opt, "Some", vec![self.pat_bind(&vname)]),
                        body: self.ex(ExprKind::Block(self.block(some_stmts))),
                        span: self.span,
                    },
                    MatchArm {
                        pattern: self.pat_variant(&opt, "None", Vec::new()),
                        body: self.ex(ExprKind::Block(self.block(none_stmts))),
                        span: self.span,
                    },
                ],
            });
            stmts.push(self.stmt_expr(m));
            return;
        }
        if let Some(inner) = self.env.vec_inner(ty) {
            let opt = self.env.lang_option.clone().unwrap();
            let nvar = self.fresh("vn");
            let ivar = self.fresh("vi");
            let pvar = self.fresh("vp");
            stmts.push(self.stmt_let(
                false,
                &nvar,
                Some(self.path_ty("usize")),
                self.mcall(val.clone(), "count", Vec::new()),
            ));
            let bcall = self.mcall(self.ident("encoder"), "begin_seq", vec![self.ident(&nvar)]);
            self.check_status_stmts(bcall, stmts);
            stmts.push(self.stmt_let(true, &ivar, Some(self.path_ty("usize")), self.usize_lit(0)));
            let mut elem_stmts = Vec::new();
            let deref = self.ex(ExprKind::Unary {
                op: UnaryOp::Deref,
                operand: Box::new(self.ident(&pvar)),
            });
            self.emit_encode_val(deref, inner, owner_name, field_label, &mut elem_stmts);
            let at_match = self.ex(ExprKind::Match {
                scrutinee: Box::new(self.mcall(val, "at_ptr", vec![self.ident(&ivar)])),
                arms: vec![
                    MatchArm {
                        pattern: self.pat_variant(&opt, "Some", vec![self.pat_bind(&pvar)]),
                        body: self.ex(ExprKind::Block(self.block(elem_stmts))),
                        span: self.span,
                    },
                    MatchArm {
                        pattern: self.pat_variant(&opt, "None", Vec::new()),
                        body: self.ex(ExprKind::Block(self.block(Vec::new()))),
                        span: self.span,
                    },
                ],
            });
            let inc = self.stmt_assign(
                &ivar,
                self.binary(BinOp::AddWrap, self.ident(&ivar), self.usize_lit(1)),
            );
            stmts.push(Stmt {
                kind: StmtKind::While {
                    cond: self.binary(BinOp::Lt, self.ident(&ivar), self.ident(&nvar)),
                    body: self.block(vec![self.stmt_expr(at_match), inc]),
                    attributes: Vec::new(),
                },
                span: self.span,
            });
            let ecall = self.mcall(self.ident("encoder"), "end_seq", Vec::new());
            self.check_status_stmts(ecall, stmts);
            return;
        }
        if let Some(inner) = self.env.string_map_inner(ty) {
            let opt = self.env.lang_option.clone().unwrap();
            let cnt = self.fresh("mc");
            let cap = self.fresh("mcap");
            let slot = self.fresh("ms");
            let kp = self.fresh("mkp");
            let vp = self.fresh("mvp");
            stmts.push(self.stmt_let(
                false,
                &cnt,
                Some(self.path_ty("usize")),
                self.mcall(val.clone(), "count", Vec::new()),
            ));
            let bcall = self.mcall(self.ident("encoder"), "begin_map", vec![self.ident(&cnt)]);
            self.check_status_stmts(bcall, stmts);
            stmts.push(self.stmt_let(
                false,
                &cap,
                Some(self.path_ty("usize")),
                self.mcall(val.clone(), "slot_capacity", Vec::new()),
            ));
            stmts.push(self.stmt_let(true, &slot, Some(self.path_ty("usize")), self.usize_lit(0)));
            let mut kv_stmts = Vec::new();
            let k_deref = self.ex(ExprKind::Unary {
                op: UnaryOp::Deref,
                operand: Box::new(self.ident(&kp)),
            });
            let kcall = self.mcall(
                self.ident("encoder"),
                "write_key",
                vec![self.mcall(k_deref, "view", Vec::new())],
            );
            self.check_status_stmts(kcall, &mut kv_stmts);
            let mut val_stmts = Vec::new();
            let v_deref = self.ex(ExprKind::Unary {
                op: UnaryOp::Deref,
                operand: Box::new(self.ident(&vp)),
            });
            self.emit_encode_val(v_deref, inner, owner_name, field_label, &mut val_stmts);
            kv_stmts.push(self.stmt_expr(self.ex(ExprKind::Match {
                scrutinee: Box::new(self.mcall(
                    val.clone(),
                    "value_ptr_at_slot",
                    vec![self.ident(&slot)],
                )),
                arms: vec![
                    MatchArm {
                        pattern: self.pat_variant(&opt, "Some", vec![self.pat_bind(&vp)]),
                        body: self.ex(ExprKind::Block(self.block(val_stmts))),
                        span: self.span,
                    },
                    MatchArm {
                        pattern: self.pat_variant(&opt, "None", Vec::new()),
                        body: self.ex(ExprKind::Block(self.block(Vec::new()))),
                        span: self.span,
                    },
                ],
            })));
            let km = self.ex(ExprKind::Match {
                scrutinee: Box::new(self.mcall(val, "key_ptr_at_slot", vec![self.ident(&slot)])),
                arms: vec![
                    MatchArm {
                        pattern: self.pat_variant(&opt, "Some", vec![self.pat_bind(&kp)]),
                        body: self.ex(ExprKind::Block(self.block(kv_stmts))),
                        span: self.span,
                    },
                    MatchArm {
                        pattern: self.pat_variant(&opt, "None", Vec::new()),
                        body: self.ex(ExprKind::Block(self.block(Vec::new()))),
                        span: self.span,
                    },
                ],
            });
            let inc = self.stmt_assign(
                &slot,
                self.binary(BinOp::AddWrap, self.ident(&slot), self.usize_lit(1)),
            );
            stmts.push(Stmt {
                kind: StmtKind::While {
                    cond: self.binary(BinOp::Lt, self.ident(&slot), self.ident(&cap)),
                    body: self.block(vec![self.stmt_expr(km), inc]),
                    attributes: Vec::new(),
                },
                span: self.span,
            });
            let ecall = self.mcall(self.ident("encoder"), "end_map", Vec::new());
            self.check_status_stmts(ecall, stmts);
            return;
        }
        match &ty.kind {
            TypeKind::Path(p) if is_signed_int(p) => {
                let arg = if p == "i64" {
                    val
                } else {
                    self.cast(val, self.path_ty("i64"))
                };
                let call = self.mcall(self.ident("encoder"), "write_i64", vec![arg]);
                self.check_status_stmts(call, stmts);
            }
            TypeKind::Path(p) if is_unsigned_int(p) => {
                let arg = if p == "u64" {
                    val
                } else {
                    self.cast(val, self.path_ty("u64"))
                };
                let call = self.mcall(self.ident("encoder"), "write_u64", vec![arg]);
                self.check_status_stmts(call, stmts);
            }
            TypeKind::Path(p) if is_float(p) => {
                let arg = if p == "f64" {
                    val
                } else {
                    self.cast(val, self.path_ty("f64"))
                };
                let call = self.mcall(self.ident("encoder"), "write_f64", vec![arg]);
                self.check_status_stmts(call, stmts);
            }
            TypeKind::Path(p) if p == "bool" => {
                let call = self.mcall(self.ident("encoder"), "write_bool", vec![val]);
                self.check_status_stmts(call, stmts);
            }
            TypeKind::Path(p) if p == "str" => {
                let call = self.mcall(self.ident("encoder"), "write_str", vec![val]);
                self.check_status_stmts(call, stmts);
            }
            TypeKind::Path(_) | TypeKind::Generic { .. } => {
                let call = self.mcall(val, "encode", vec![self.ident("encoder")]);
                self.check_status_stmts(call, stmts);
            }
            TypeKind::RawPtr(_) | TypeKind::FnPtr { .. } => {
                self.err(format!(
                    "cannot derive `Encode` for `{}`: `{}` has pointer type; mark it `#[skip]` or implement `Encode` manually",
                    leaf_name(owner_name),
                    field_label
                ));
            }
            _ => {
                self.err(format!(
                    "cannot derive `Encode` for `{}`: `{}` has unsupported field type",
                    leaf_name(owner_name),
                    field_label
                ));
            }
        }
    }

    // ───────────────────── recursive value decode ─────────────────────

    /// Emit statements that decode a value of type `ty` from `decoder` and
    /// bind it to a fresh local variable whose name is returned.
    fn emit_decode_val(
        &mut self,
        ty: &Type,
        ret_ok_ty: &Type,
        path_seg: Option<&str>,
        owner_name: &str,
        field_label: &str,
        stmts: &mut Vec<Stmt>,
    ) -> String {
        if self.env.is_text_ty(ty) {
            let v = self.fresh("txt");
            let call = self.mcall(self.ident("decoder"), "read_text", Vec::new());
            self.guard_ok(call, Some(&v), ret_ok_ty, path_seg, stmts);
            return v;
        }
        if let Some(inner) = self.env.option_inner(ty) {
            let out = self.fresh("opt");
            stmts.push(self.stmt_let(true, &out, Some(ty.clone()), self.opt_none(inner.clone())));
            let mut null_stmts = Vec::new();
            let rc = self.mcall(self.ident("decoder"), "read_null", Vec::new());
            self.guard_ok(rc, None, ret_ok_ty, path_seg, &mut null_stmts);
            let mut val_stmts = Vec::new();
            let iv = self.emit_decode_val(
                inner,
                ret_ok_ty,
                path_seg,
                owner_name,
                field_label,
                &mut val_stmts,
            );
            val_stmts.push(self.stmt_assign(&out, self.opt_some(inner.clone(), self.ident(&iv))));
            stmts.push(self.stmt_expr(self.ex(ExprKind::If {
                cond: Box::new(self.mcall(self.ident("decoder"), "is_null", Vec::new())),
                then: self.block(null_stmts),
                else_branch: Some(Box::new(self.ex(ExprKind::Block(self.block(val_stmts))))),
            })));
            return out;
        }
        if let Some(inner) = self.env.vec_inner(ty) {
            let vec_name = self.env.lang_vec.clone().unwrap();
            let vec_new = format!("{}new", module_prefix(&vec_name));
            let bcall = self.mcall(self.ident("decoder"), "begin_seq", Vec::new());
            self.guard_ok(bcall, None, ret_ok_ty, path_seg, stmts);
            let out = self.fresh("vec");
            stmts.push(self.stmt_let(
                true,
                &out,
                Some(ty.clone()),
                self.fcall(&vec_new, vec![inner.clone()], Vec::new()),
            ));
            let mut loop_stmts = Vec::new();
            let elem = self.emit_decode_val(
                inner,
                ret_ok_ty,
                path_seg,
                owner_name,
                field_label,
                &mut loop_stmts,
            );
            let app = self.fresh("app");
            loop_stmts.push(self.stmt_let(
                false,
                &app,
                self.env.status_ty.clone(),
                self.mcall(self.ident(&out), "append", vec![self.ident(&elem)]),
            ));
            stmts.push(Stmt {
                kind: StmtKind::While {
                    cond: self.mcall(self.ident("decoder"), "has_next_seq", Vec::new()),
                    body: self.block(loop_stmts),
                    attributes: Vec::new(),
                },
                span: self.span,
            });
            let ecall = self.mcall(self.ident("decoder"), "end_seq", Vec::new());
            self.guard_ok(ecall, None, ret_ok_ty, path_seg, stmts);
            return out;
        }
        if let Some(inner) = self.env.string_map_inner(ty) {
            let sm_name = self.env.lang_string_map.clone().unwrap();
            let sm_new = format!("{}new", module_prefix(&sm_name));
            let opt = self.env.lang_option.clone().unwrap();
            let bcall = self.mcall(self.ident("decoder"), "begin_map", Vec::new());
            self.guard_ok(bcall, None, ret_ok_ty, path_seg, stmts);
            let out = self.fresh("map");
            stmts.push(self.stmt_let(
                true,
                &out,
                Some(ty.clone()),
                self.fcall(&sm_new, vec![inner.clone()], Vec::new()),
            ));
            let mut loop_stmts = Vec::new();
            let optk = self.fresh("mk");
            let nk = self.mcall(self.ident("decoder"), "next_key", Vec::new());
            self.guard_ok(nk, Some(&optk), ret_ok_ty, path_seg, &mut loop_stmts);
            let kbind = self.fresh("k");
            let mut some_stmts = Vec::new();
            let mv = self.emit_decode_val(
                inner,
                ret_ok_ty,
                path_seg,
                owner_name,
                field_label,
                &mut some_stmts,
            );
            let ins = self.fresh("ins");
            some_stmts.push(self.stmt_let(
                false,
                &ins,
                self.env.status_ty.clone(),
                self.mcall(
                    self.ident(&out),
                    "insert",
                    vec![self.ident(&kbind), self.ident(&mv)],
                ),
            ));
            loop_stmts.push(self.stmt_expr(self.ex(ExprKind::Match {
                scrutinee: Box::new(self.ident(&optk)),
                arms: vec![
                    MatchArm {
                        pattern: self.pat_variant(&opt, "Some", vec![self.pat_bind(&kbind)]),
                        body: self.ex(ExprKind::Block(self.block(some_stmts))),
                        span: self.span,
                    },
                    MatchArm {
                        pattern: self.pat_variant(&opt, "None", Vec::new()),
                        body: self.ex(ExprKind::Block(self.block(vec![Stmt {
                            kind: StmtKind::Break,
                            span: self.span,
                        }]))),
                        span: self.span,
                    },
                ],
            })));
            stmts.push(Stmt {
                kind: StmtKind::Loop(self.block(loop_stmts), Vec::new()),
                span: self.span,
            });
            let ecall = self.mcall(self.ident("decoder"), "end_map", Vec::new());
            self.guard_ok(ecall, None, ret_ok_ty, path_seg, stmts);
            return out;
        }

        match &ty.kind {
            TypeKind::Path(p) if is_signed_int(p) => {
                let raw = self.fresh("i");
                let call = self.mcall(self.ident("decoder"), "read_i64", Vec::new());
                self.guard_ok(call, Some(&raw), ret_ok_ty, path_seg, stmts);
                if p == "i64" {
                    return raw;
                }
                let out = self.fresh("ic");
                stmts.push(self.stmt_let(
                    false,
                    &out,
                    Some(ty.clone()),
                    self.cast(self.ident(&raw), ty.clone()),
                ));
                out
            }
            TypeKind::Path(p) if is_unsigned_int(p) => {
                let raw = self.fresh("u");
                let call = self.mcall(self.ident("decoder"), "read_u64", Vec::new());
                self.guard_ok(call, Some(&raw), ret_ok_ty, path_seg, stmts);
                if p == "u64" {
                    return raw;
                }
                let out = self.fresh("uc");
                stmts.push(self.stmt_let(
                    false,
                    &out,
                    Some(ty.clone()),
                    self.cast(self.ident(&raw), ty.clone()),
                ));
                out
            }
            TypeKind::Path(p) if is_float(p) => {
                let raw = self.fresh("f");
                let call = self.mcall(self.ident("decoder"), "read_f64", Vec::new());
                self.guard_ok(call, Some(&raw), ret_ok_ty, path_seg, stmts);
                if p == "f64" {
                    return raw;
                }
                let out = self.fresh("fc");
                stmts.push(self.stmt_let(
                    false,
                    &out,
                    Some(ty.clone()),
                    self.cast(self.ident(&raw), ty.clone()),
                ));
                out
            }
            TypeKind::Path(p) if p == "bool" => {
                let out = self.fresh("b");
                let call = self.mcall(self.ident("decoder"), "read_bool", Vec::new());
                self.guard_ok(call, Some(&out), ret_ok_ty, path_seg, stmts);
                out
            }
            TypeKind::Path(p) if p == "str" => {
                self.err(format!(
                    "cannot derive `Decode` for `{}`: `{}` is borrowed `str`; use `Text` or mark `#[skip]`",
                    leaf_name(owner_name),
                    field_label
                ));
                let out = self.fresh("bad");
                stmts.push(self.stmt_let(false, &out, Some(ty.clone()), self.str_lit("")));
                out
            }
            TypeKind::Path(p) => {
                let out = self.fresh("nom");
                let call = self.assoc_call(p, "decode", vec![self.ident("decoder")]);
                self.guard_ok(call, Some(&out), ret_ok_ty, path_seg, stmts);
                out
            }
            TypeKind::Generic { name, args } => {
                let out = self.fresh("gnom");
                let call = self.generic_assoc_call(
                    name,
                    args.clone(),
                    "decode",
                    vec![self.ident("decoder")],
                );
                self.guard_ok(call, Some(&out), ret_ok_ty, path_seg, stmts);
                out
            }
            TypeKind::RawPtr(_) | TypeKind::FnPtr { .. } => {
                self.err(format!(
                    "cannot derive `Decode` for `{}`: `{}` has pointer type; mark it `#[skip]` or implement `Decode` manually",
                    leaf_name(owner_name),
                    field_label
                ));
                self.fresh("bad")
            }
            _ => {
                self.err(format!(
                    "cannot derive `Decode` for `{}`: `{}` has unsupported field type",
                    leaf_name(owner_name),
                    field_label
                ));
                self.fresh("bad")
            }
        }
    }

    // ───────────────────── default value synthesis ─────────────────────

    fn emit_default_expr(
        &mut self,
        ty: &Type,
        owner_name: &str,
        field_label: &str,
    ) -> Expr {
        if self.env.is_text_ty(ty) {
            return self.mcall(self.str_lit(""), "to_text", Vec::new());
        }
        if let Some(inner) = self.env.option_inner(ty) {
            return self.opt_none(inner.clone());
        }
        if let Some(inner) = self.env.vec_inner(ty) {
            let vec_name = self.env.lang_vec.clone().unwrap();
            let vec_new = format!("{}new", module_prefix(&vec_name));
            return self.fcall(&vec_new, vec![inner.clone()], Vec::new());
        }
        if let Some(inner) = self.env.string_map_inner(ty) {
            let sm_name = self.env.lang_string_map.clone().unwrap();
            let sm_new = format!("{}new", module_prefix(&sm_name));
            return self.fcall(&sm_new, vec![inner.clone()], Vec::new());
        }
        match &ty.kind {
            TypeKind::Path(p) if is_signed_int(p) || is_unsigned_int(p) => {
                self.cast(self.ex(ExprKind::IntLit(0, NumSuffix::None)), ty.clone())
            }
            TypeKind::Path(p) if is_float(p) => {
                self.cast(self.ex(ExprKind::FloatLit(0.0, NumSuffix::None)), ty.clone())
            }
            TypeKind::Path(p) if p == "bool" => self.bool_lit(false),
            TypeKind::Path(p) if p == "str" => self.str_lit(""),
            TypeKind::RawPtr(_) => self.cast(
                self.ex(ExprKind::IntLit(0, NumSuffix::None)),
                ty.clone(),
            ),
            _ => {
                self.err(format!(
                    "cannot derive default value for `{}`.`{}` (supported for numbers, `bool`, `Text`, `Option`, `Vec`, `StringMap`, and pointers)",
                    leaf_name(owner_name),
                    field_label
                ));
                self.bool_lit(false)
            }
        }
    }

    // ───────────────────── recursive schema emission ─────────────────────

    fn emit_schema_ty(
        &mut self,
        ty: &Type,
        owner_name: &str,
        field_label: &str,
        stmts: &mut Vec<Stmt>,
    ) {
        let prim_ty = self.env.codec_sym("SchemaPrimitive");
        if self.env.is_text_ty(ty) {
            stmts.push(self.stmt_expr(self.mcall(
                self.ident("builder"),
                "primitive",
                vec![self.path2(&prim_ty, "String")],
            )));
            return;
        }
        if let Some(inner) = self.env.option_inner(ty) {
            stmts.push(self.stmt_expr(self.mcall(
                self.ident("builder"),
                "nullable_begin",
                Vec::new(),
            )));
            self.emit_schema_ty(inner, owner_name, field_label, stmts);
            stmts.push(self.stmt_expr(self.mcall(
                self.ident("builder"),
                "nullable_end",
                Vec::new(),
            )));
            return;
        }
        if let Some(inner) = self.env.vec_inner(ty) {
            stmts.push(self.stmt_expr(self.mcall(
                self.ident("builder"),
                "array_begin",
                Vec::new(),
            )));
            self.emit_schema_ty(inner, owner_name, field_label, stmts);
            stmts.push(self.stmt_expr(self.mcall(
                self.ident("builder"),
                "array_end",
                Vec::new(),
            )));
            return;
        }
        if let Some(inner) = self.env.string_map_inner(ty) {
            stmts.push(self.stmt_expr(self.mcall(
                self.ident("builder"),
                "map_begin",
                Vec::new(),
            )));
            self.emit_schema_ty(inner, owner_name, field_label, stmts);
            stmts.push(self.stmt_expr(self.mcall(
                self.ident("builder"),
                "map_end",
                Vec::new(),
            )));
            return;
        }
        match &ty.kind {
            TypeKind::Path(p) if is_signed_int(p) || is_unsigned_int(p) => {
                stmts.push(self.stmt_expr(self.mcall(
                    self.ident("builder"),
                    "primitive",
                    vec![self.path2(&prim_ty, "Integer")],
                )));
            }
            TypeKind::Path(p) if is_float(p) => {
                stmts.push(self.stmt_expr(self.mcall(
                    self.ident("builder"),
                    "primitive",
                    vec![self.path2(&prim_ty, "Number")],
                )));
            }
            TypeKind::Path(p) if p == "bool" => {
                stmts.push(self.stmt_expr(self.mcall(
                    self.ident("builder"),
                    "primitive",
                    vec![self.path2(&prim_ty, "Bool")],
                )));
            }
            TypeKind::Path(p) if p == "str" => {
                stmts.push(self.stmt_expr(self.mcall(
                    self.ident("builder"),
                    "primitive",
                    vec![self.path2(&prim_ty, "String")],
                )));
            }
            TypeKind::Path(p) => {
                stmts.push(self.stmt_expr(self.assoc_call(
                    p,
                    "schema",
                    vec![self.ident("builder")],
                )));
            }
            TypeKind::Generic { name, args } => {
                stmts.push(self.stmt_expr(self.generic_assoc_call(
                    name,
                    args.clone(),
                    "schema",
                    vec![self.ident("builder")],
                )));
            }
            _ => {
                self.err(format!(
                    "cannot derive `Schema` for `{}`: `{}` has unsupported field type",
                    leaf_name(owner_name),
                    field_label
                ));
            }
        }
    }

    // ───────────────────── struct synthesizers ─────────────────────

    fn synth_struct_encode(&mut self, s: &StructDecl) -> Method {
        let mut stmts = Vec::new();
        let active: Vec<&StructField> = s
            .fields
            .iter()
            .filter(|f| !attr_flag(&f.attributes, "skip"))
            .collect();
        let bcall = self.mcall(
            self.ident("encoder"),
            "begin_map",
            vec![self.usize_lit(active.len())],
        );
        self.check_status_stmts(bcall, &mut stmts);
        for f in active {
            let wire = attr_str(&f.attributes, "rename").unwrap_or(&f.name.name);
            let kcall = self.mcall(self.ident("encoder"), "write_key", vec![self.str_lit(wire)]);
            self.check_status_stmts(kcall, &mut stmts);
            let fexpr = self.field(self.ident("self"), &f.name.name);
            self.emit_encode_val(fexpr, &f.ty, &s.name.name, &f.name.name, &mut stmts);
        }
        stmts.push(self.stmt_return(Some(self.mcall(
            self.ident("encoder"),
            "end_map",
            Vec::new(),
        ))));
        self.encode_method(stmts)
    }

    fn synth_struct_decode(&mut self, s: &StructDecl, target_ty: Type) -> Method {
        let opt = self.env.lang_option.clone().unwrap();
        let mut stmts = Vec::new();

        // Storage slot per non-skipped field.
        let mut slot_names: Vec<Option<String>> = Vec::with_capacity(s.fields.len());
        for f in &s.fields {
            if attr_flag(&f.attributes, "skip") {
                slot_names.push(None);
                continue;
            }
            let slot = self.fresh(&f.name.name);
            if let Some(inner) = self.env.option_inner(&f.ty) {
                stmts.push(self.stmt_let(
                    true,
                    &slot,
                    Some(f.ty.clone()),
                    self.opt_none(inner.clone()),
                ));
            } else {
                let slot_ty = self.generic_ty(&opt, vec![f.ty.clone()]);
                stmts.push(self.stmt_let(
                    true,
                    &slot,
                    Some(slot_ty),
                    self.opt_none(f.ty.clone()),
                ));
            }
            slot_names.push(Some(slot));
        }

        let bcall = self.mcall(self.ident("decoder"), "begin_map", Vec::new());
        self.guard_ok(bcall, None, &target_ty, None, &mut stmts);

        // Key-dispatch loop.
        let mut loop_stmts = Vec::new();
        let optk = self.fresh("nk");
        let nkcall = self.mcall(self.ident("decoder"), "next_key", Vec::new());
        self.guard_ok(nkcall, Some(&optk), &target_ty, None, &mut loop_stmts);
        let kname = self.fresh("key");

        // Build if / else-if chain over wire field names, with skip_value fallback.
        let mut else_chain: Vec<Stmt> = Vec::new();
        let skip_call = self.mcall(self.ident("decoder"), "skip_value", Vec::new());
        self.guard_ok(skip_call, None, &target_ty, None, &mut else_chain);
        let mut chain_expr: Expr = self.ex(ExprKind::Block(self.block(else_chain)));

        for (idx, f) in s.fields.iter().enumerate().rev() {
            let Some(slot) = &slot_names[idx] else {
                continue;
            };
            let wire = attr_str(&f.attributes, "rename").unwrap_or(&f.name.name);
            let mut arm_stmts = Vec::new();
            let decoded = self.emit_decode_val(
                &f.ty,
                &target_ty,
                Some(wire),
                &s.name.name,
                &f.name.name,
                &mut arm_stmts,
            );
            if self.env.option_inner(&f.ty).is_some() {
                arm_stmts.push(self.stmt_assign(slot, self.ident(&decoded)));
            } else {
                arm_stmts.push(self.stmt_assign(
                    slot,
                    self.opt_some(f.ty.clone(), self.ident(&decoded)),
                ));
            }
            let cond = self.binary(
                BinOp::Eq,
                self.mcall(self.ident(&kname), "view", Vec::new()),
                self.str_lit(wire),
            );
            chain_expr = self.ex(ExprKind::If {
                cond: Box::new(cond),
                then: self.block(arm_stmts),
                else_branch: Some(Box::new(chain_expr)),
            });
        }

        let km = self.ex(ExprKind::Match {
            scrutinee: Box::new(self.ident(&optk)),
            arms: vec![
                MatchArm {
                    pattern: self.pat_variant(&opt, "Some", vec![self.pat_bind(&kname)]),
                    body: chain_expr,
                    span: self.span,
                },
                MatchArm {
                    pattern: self.pat_variant(&opt, "None", Vec::new()),
                    body: self.ex(ExprKind::Block(self.block(vec![Stmt {
                        kind: StmtKind::Break,
                        span: self.span,
                    }]))),
                    span: self.span,
                },
            ],
        });
        loop_stmts.push(self.stmt_expr(km));
        stmts.push(Stmt {
            kind: StmtKind::Loop(self.block(loop_stmts), Vec::new()),
            span: self.span,
        });

        let ecall = self.mcall(self.ident("decoder"), "end_map", Vec::new());
        self.guard_ok(ecall, None, &target_ty, None, &mut stmts);

        // Unpack fields & construct struct.
        let mut lit_fields = Vec::with_capacity(s.fields.len());
        for (idx, f) in s.fields.iter().enumerate() {
            let val_expr = if attr_flag(&f.attributes, "skip") {
                self.emit_default_expr(&f.ty, &s.name.name, &f.name.name)
            } else {
                let slot = slot_names[idx].as_ref().unwrap();
                if self.env.option_inner(&f.ty).is_some() {
                    self.ident(slot)
                } else if attr_flag(&f.attributes, "default") {
                    let vbind = self.fresh("dv");
                    let def_expr = self.emit_default_expr(&f.ty, &s.name.name, &f.name.name);
                    self.ex(ExprKind::Match {
                        scrutinee: Box::new(self.ident(slot)),
                        arms: vec![
                            MatchArm {
                                pattern: self.pat_variant(&opt, "Some", vec![self.pat_bind(&vbind)]),
                                body: self.ident(&vbind),
                                span: self.span,
                            },
                            MatchArm {
                                pattern: self.pat_variant(&opt, "None", Vec::new()),
                                body: def_expr,
                                span: self.span,
                            },
                        ],
                    })
                } else {
                    let wire = attr_str(&f.attributes, "rename").unwrap_or(&f.name.name);
                    let fbind = self.fresh("req");
                    stmts.push(Stmt {
                        kind: StmtKind::GuardLet {
                            pattern: self.pat_variant(&opt, "Some", vec![self.pat_bind(&fbind)]),
                            scrutinee: self.ident(slot),
                            complement: None,
                            else_body: self.block(vec![self.stmt_return(Some(
                                self.result_err(
                                    target_ty.clone(),
                                    self.decode_error_expr(
                                        "MissingField",
                                        "missing required field",
                                        wire,
                                    ),
                                ),
                            ))]),
                            mutable: false,
                        },
                        span: self.span,
                    });
                    self.ident(&fbind)
                }
            };
            lit_fields.push(StructLitField {
                name: self.id(&f.name.name),
                value: val_expr,
                span: self.span,
            });
        }

        let constructed = match &target_ty.kind {
            TypeKind::Generic { name, args } => self.ex(ExprKind::GenericStructLit {
                name: self.id(name),
                type_args: args.clone(),
                fields: lit_fields,
            }),
            _ => self.ex(ExprKind::StructLit {
                name: self.id(&s.name.name),
                fields: lit_fields,
            }),
        };
        stmts.push(self.stmt_return(Some(self.result_ok(target_ty.clone(), constructed))));
        self.decode_method(target_ty, stmts)
    }

    fn synth_struct_schema(&mut self, s: &StructDecl) -> Method {
        let mut stmts = Vec::new();
        let doc = attr_str(&s.attributes, "doc").unwrap_or("");
        stmts.push(self.stmt_expr(self.mcall(
            self.ident("builder"),
            "object_begin",
            vec![self.str_lit(leaf_name(&s.name.name)), self.str_lit(doc)],
        )));
        for f in &s.fields {
            if attr_flag(&f.attributes, "skip") {
                continue;
            }
            let wire = attr_str(&f.attributes, "rename").unwrap_or(&f.name.name);
            let fdoc = attr_str(&f.attributes, "doc").unwrap_or("");
            let required = self.env.option_inner(&f.ty).is_none()
                && !attr_flag(&f.attributes, "default");
            stmts.push(self.stmt_expr(self.mcall(
                self.ident("builder"),
                "field_begin",
                vec![self.str_lit(wire), self.bool_lit(required), self.str_lit(fdoc)],
            )));
            self.emit_schema_ty(&f.ty, &s.name.name, &f.name.name, &mut stmts);
            stmts.push(self.stmt_expr(self.mcall(
                self.ident("builder"),
                "field_end",
                Vec::new(),
            )));
        }
        stmts.push(self.stmt_expr(self.mcall(
            self.ident("builder"),
            "object_end",
            Vec::new(),
        )));
        self.schema_method(stmts)
    }

    // ───────────────────── enum synthesizers ─────────────────────

    fn synth_enum_encode(&mut self, e: &EnumDecl) -> Method {
        let tag_key = attr_str(&e.attributes, "tag");
        let payload_free = e.variants.iter().all(|v| v.payload.is_empty());
        let mut arms = Vec::with_capacity(e.variants.len());

        for v in &e.variants {
            let wire = attr_str(&v.attributes, "rename").unwrap_or(&v.name.name);
            let mut binds = Vec::with_capacity(v.payload.len());
            let mut pats = Vec::with_capacity(v.payload.len());
            for i in 0..v.payload.len() {
                let b = self.fresh(&format!("p{i}"));
                pats.push(self.pat_bind(&b));
                binds.push(b);
            }
            let mut arm_stmts = Vec::new();
            if payload_free && tag_key.is_none() {
                arm_stmts.push(self.stmt_return(Some(self.mcall(
                    self.ident("encoder"),
                    "write_str",
                    vec![self.str_lit(wire)],
                ))));
            } else if let Some(tk) = tag_key {
                // Internally/adjacently tagged: `{"<tag>": "Variant"}` or
                // `{"<tag>": "Variant", "value": <payload>}`.
                let map_len = if v.payload.is_empty() { 1 } else { 2 };
                let bcall = self.mcall(
                    self.ident("encoder"),
                    "begin_map",
                    vec![self.usize_lit(map_len)],
                );
                self.check_status_stmts(bcall, &mut arm_stmts);
                let kcall = self.mcall(self.ident("encoder"), "write_key", vec![self.str_lit(tk)]);
                self.check_status_stmts(kcall, &mut arm_stmts);
                let vcall = self.mcall(self.ident("encoder"), "write_str", vec![self.str_lit(wire)]);
                self.check_status_stmts(vcall, &mut arm_stmts);
                if v.payload.len() == 1 {
                    let k2 = self.mcall(self.ident("encoder"), "write_key", vec![self.str_lit("value")]);
                    self.check_status_stmts(k2, &mut arm_stmts);
                    self.emit_encode_val(
                        self.ident(&binds[0]),
                        &v.payload[0],
                        &e.name.name,
                        &v.name.name,
                        &mut arm_stmts,
                    );
                } else if v.payload.len() > 1 {
                    let k2 = self.mcall(self.ident("encoder"), "write_key", vec![self.str_lit("value")]);
                    self.check_status_stmts(k2, &mut arm_stmts);
                    let sb = self.mcall(
                        self.ident("encoder"),
                        "begin_seq",
                        vec![self.usize_lit(v.payload.len())],
                    );
                    self.check_status_stmts(sb, &mut arm_stmts);
                    for (b, pty) in binds.iter().zip(v.payload.iter()) {
                        self.emit_encode_val(
                            self.ident(b),
                            pty,
                            &e.name.name,
                            &v.name.name,
                            &mut arm_stmts,
                        );
                    }
                    let se = self.mcall(self.ident("encoder"), "end_seq", Vec::new());
                    self.check_status_stmts(se, &mut arm_stmts);
                }
                arm_stmts.push(self.stmt_return(Some(self.mcall(
                    self.ident("encoder"),
                    "end_map",
                    Vec::new(),
                ))));
            } else {
                // Externally tagged (default): unit -> `"Variant"`,
                // 1 payload -> `{"Variant": p0}`, N payloads -> `{"Variant": [p0, ...]}`.
                if v.payload.is_empty() {
                    arm_stmts.push(self.stmt_return(Some(self.mcall(
                        self.ident("encoder"),
                        "write_str",
                        vec![self.str_lit(wire)],
                    ))));
                } else {
                    let bcall = self.mcall(self.ident("encoder"), "begin_map", vec![self.usize_lit(1)]);
                    self.check_status_stmts(bcall, &mut arm_stmts);
                    let kcall = self.mcall(self.ident("encoder"), "write_key", vec![self.str_lit(wire)]);
                    self.check_status_stmts(kcall, &mut arm_stmts);
                    if v.payload.len() == 1 {
                        self.emit_encode_val(
                            self.ident(&binds[0]),
                            &v.payload[0],
                            &e.name.name,
                            &v.name.name,
                            &mut arm_stmts,
                        );
                    } else {
                        let sb = self.mcall(
                            self.ident("encoder"),
                            "begin_seq",
                            vec![self.usize_lit(v.payload.len())],
                        );
                        self.check_status_stmts(sb, &mut arm_stmts);
                        for (b, pty) in binds.iter().zip(v.payload.iter()) {
                            self.emit_encode_val(
                                self.ident(b),
                                pty,
                                &e.name.name,
                                &v.name.name,
                                &mut arm_stmts,
                            );
                        }
                        let se = self.mcall(self.ident("encoder"), "end_seq", Vec::new());
                        self.check_status_stmts(se, &mut arm_stmts);
                    }
                    arm_stmts.push(self.stmt_return(Some(self.mcall(
                        self.ident("encoder"),
                        "end_map",
                        Vec::new(),
                    ))));
                }
            }
            arms.push(MatchArm {
                pattern: self.pat_variant(&e.name.name, &v.name.name, pats),
                body: self.ex(ExprKind::Block(self.block(arm_stmts))),
                span: self.span,
            });
        }

        let m = self.ex(ExprKind::Match {
            scrutinee: Box::new(self.ident("self")),
            arms,
        });
        let stmts = vec![self.stmt_expr(m), self.stmt_return(Some(self.status_ok()))];
        self.encode_method(stmts)
    }

    fn synth_enum_decode(&mut self, e: &EnumDecl, target_ty: Type) -> Method {
        let opt = self.env.lang_option.clone().unwrap();
        let tag_key = attr_str(&e.attributes, "tag");
        let payload_free = e.variants.iter().all(|v| v.payload.is_empty());
        let mut stmts = Vec::new();

        if payload_free && tag_key.is_none() {
            let sname = self.fresh("tag");
            let rcall = self.mcall(self.ident("decoder"), "read_text", Vec::new());
            self.guard_ok(rcall, Some(&sname), &target_ty, None, &mut stmts);
            for v in &e.variants {
                let wire = attr_str(&v.attributes, "rename").unwrap_or(&v.name.name);
                let cond = self.binary(
                    BinOp::Eq,
                    self.mcall(self.ident(&sname), "view", Vec::new()),
                    self.str_lit(wire),
                );
                let ctor = self.enum_ctor(e, &target_ty, &v.name.name, Vec::new());
                stmts.push(self.stmt_expr(self.ex(ExprKind::If {
                    cond: Box::new(cond),
                    then: self.block(vec![
                        self.stmt_return(Some(self.result_ok(target_ty.clone(), ctor))),
                    ]),
                    else_branch: None,
                })));
            }
            stmts.push(self.stmt_return(Some(self.result_err(
                target_ty.clone(),
                self.decode_error_expr("UnknownVariant", "unknown enum variant", ""),
            ))));
            return self.decode_method(target_ty, stmts);
        }

        if let Some(tk) = tag_key {
            // Adjacently tagged object: `{"<tk>": "Variant", "value": ...}`.
            // Read keys in order; supports `<tk>` appearing before `"value"`.
            let bcall = self.mcall(self.ident("decoder"), "begin_map", Vec::new());
            self.guard_ok(bcall, None, &target_ty, None, &mut stmts);
            let tname = self.fresh("tag_val");
            let text_ty = self.path_ty(self.env.lang_string.as_deref().unwrap());
            let opt_text_ty = self.generic_ty(&opt, vec![text_ty.clone()]);
            stmts.push(self.stmt_let(
                true,
                &tname,
                Some(opt_text_ty),
                self.opt_none(text_ty.clone()),
            ));
            let res_slot = self.fresh("eres");
            let opt_res_ty = self.generic_ty(&opt, vec![target_ty.clone()]);
            stmts.push(self.stmt_let(
                true,
                &res_slot,
                Some(opt_res_ty),
                self.opt_none(target_ty.clone()),
            ));

            let mut loop_stmts = Vec::new();
            let optk = self.fresh("nk");
            let nk = self.mcall(self.ident("decoder"), "next_key", Vec::new());
            self.guard_ok(nk, Some(&optk), &target_ty, None, &mut loop_stmts);
            let kbind = self.fresh("k");

            // Handle `"<tk>"` key.
            let mut tk_stmts = Vec::new();
            let tv = self.fresh("tv");
            let rtv = self.mcall(self.ident("decoder"), "read_text", Vec::new());
            self.guard_ok(rtv, Some(&tv), &target_ty, Some(tk), &mut tk_stmts);
            tk_stmts.push(self.stmt_assign(&tname, self.opt_some(text_ty.clone(), self.ident(&tv))));

            // Handle `"value"` key — dispatch on captured tag string.
            let mut val_stmts = Vec::new();
            let cur_tag = self.fresh("ct");
            val_stmts.push(Stmt {
                kind: StmtKind::GuardLet {
                    pattern: self.pat_variant(&opt, "Some", vec![self.pat_bind(&cur_tag)]),
                    scrutinee: self.ident(&tname),
                    complement: None,
                    else_body: self.block(vec![self.stmt_return(Some(self.result_err(
                        target_ty.clone(),
                        self.decode_error_expr("MissingField", "tag field must precede value", tk),
                    )))]),
                    mutable: false,
                },
                span: self.span,
            });
            // Re-put `cur_tag` back after matching or inspect via chain.
            for v in &e.variants {
                if v.payload.is_empty() {
                    continue;
                }
                let wire = attr_str(&v.attributes, "rename").unwrap_or(&v.name.name);
                let mut v_stmts = Vec::new();
                let ctor = self.decode_variant_payload(e, v, &target_ty, Some("value"), &mut v_stmts);
                v_stmts.push(self.stmt_assign(
                    &res_slot,
                    self.opt_some(target_ty.clone(), ctor),
                ));
                let cond = self.binary(
                    BinOp::Eq,
                    self.mcall(self.ident(&cur_tag), "view", Vec::new()),
                    self.str_lit(wire),
                );
                val_stmts.push(self.stmt_expr(self.ex(ExprKind::If {
                    cond: Box::new(cond),
                    then: self.block(v_stmts),
                    else_branch: None,
                })));
            }
            val_stmts.push(self.stmt_assign(
                &tname,
                self.opt_some(text_ty.clone(), self.ident(&cur_tag)),
            ));

            let mut skip_stmts = Vec::new();
            let sc = self.mcall(self.ident("decoder"), "skip_value", Vec::new());
            self.guard_ok(sc, None, &target_ty, None, &mut skip_stmts);

            let key_if = self.ex(ExprKind::If {
                cond: Box::new(self.binary(
                    BinOp::Eq,
                    self.mcall(self.ident(&kbind), "view", Vec::new()),
                    self.str_lit(tk),
                )),
                then: self.block(tk_stmts),
                else_branch: Some(Box::new(self.ex(ExprKind::If {
                    cond: Box::new(self.binary(
                        BinOp::Eq,
                        self.mcall(self.ident(&kbind), "view", Vec::new()),
                        self.str_lit("value"),
                    )),
                    then: self.block(val_stmts),
                    else_branch: Some(Box::new(self.ex(ExprKind::Block(self.block(skip_stmts))))),
                }))),
            });
            loop_stmts.push(self.stmt_expr(self.ex(ExprKind::Match {
                scrutinee: Box::new(self.ident(&optk)),
                arms: vec![
                    MatchArm {
                        pattern: self.pat_variant(&opt, "Some", vec![self.pat_bind(&kbind)]),
                        body: key_if,
                        span: self.span,
                    },
                    MatchArm {
                        pattern: self.pat_variant(&opt, "None", Vec::new()),
                        body: self.ex(ExprKind::Block(self.block(vec![Stmt {
                            kind: StmtKind::Break,
                            span: self.span,
                        }]))),
                        span: self.span,
                    },
                ],
            })));
            stmts.push(Stmt {
                kind: StmtKind::Loop(self.block(loop_stmts), Vec::new()),
                span: self.span,
            });
            let ecall = self.mcall(self.ident("decoder"), "end_map", Vec::new());
            self.guard_ok(ecall, None, &target_ty, None, &mut stmts);

            // If a payload variant was decoded, return it; otherwise check unit variants.
            let done_val = self.fresh("dv");
            let mut unit_stmts = Vec::new();
            let utag = self.fresh("ut");
            unit_stmts.push(Stmt {
                kind: StmtKind::GuardLet {
                    pattern: self.pat_variant(&opt, "Some", vec![self.pat_bind(&utag)]),
                    scrutinee: self.ident(&tname),
                    complement: None,
                    else_body: self.block(vec![self.stmt_return(Some(self.result_err(
                        target_ty.clone(),
                        self.decode_error_expr("MissingField", "missing enum tag field", tk),
                    )))]),
                    mutable: false,
                },
                span: self.span,
            });
            for v in &e.variants {
                if !v.payload.is_empty() {
                    continue;
                }
                let wire = attr_str(&v.attributes, "rename").unwrap_or(&v.name.name);
                let ctor = self.enum_ctor(e, &target_ty, &v.name.name, Vec::new());
                let cond = self.binary(
                    BinOp::Eq,
                    self.mcall(self.ident(&utag), "view", Vec::new()),
                    self.str_lit(wire),
                );
                unit_stmts.push(self.stmt_expr(self.ex(ExprKind::If {
                    cond: Box::new(cond),
                    then: self.block(vec![
                        self.stmt_return(Some(self.result_ok(target_ty.clone(), ctor))),
                    ]),
                    else_branch: None,
                })));
            }
            unit_stmts.push(self.stmt_return(Some(self.result_err(
                target_ty.clone(),
                self.decode_error_expr("UnknownVariant", "unknown or incomplete tagged enum variant", tk),
            ))));
            stmts.push(self.stmt_expr(self.ex(ExprKind::Match {
                scrutinee: Box::new(self.ident(&res_slot)),
                arms: vec![
                    MatchArm {
                        pattern: self.pat_variant(&opt, "Some", vec![self.pat_bind(&done_val)]),
                        body: self.ex(ExprKind::Block(self.block(vec![self.stmt_return(Some(
                            self.result_ok(target_ty.clone(), self.ident(&done_val)),
                        ))]))),
                        span: self.span,
                    },
                    MatchArm {
                        pattern: self.pat_variant(&opt, "None", Vec::new()),
                        body: self.ex(ExprKind::Block(self.block(unit_stmts))),
                        span: self.span,
                    },
                ],
            })));
            stmts.push(self.stmt_return(Some(self.result_err(
                target_ty.clone(),
                self.decode_error_expr("UnknownVariant", "unknown enum variant", ""),
            ))));
            return self.decode_method(target_ty, stmts);
        }

        // Externally tagged (default): string for unit variants, single-key map for payload variants.
        let mut str_stmts = Vec::new();
        let stag = self.fresh("utag");
        let rcall = self.mcall(self.ident("decoder"), "read_text", Vec::new());
        self.guard_ok(rcall, Some(&stag), &target_ty, None, &mut str_stmts);
        for v in &e.variants {
            if !v.payload.is_empty() {
                continue;
            }
            let wire = attr_str(&v.attributes, "rename").unwrap_or(&v.name.name);
            let ctor = self.enum_ctor(e, &target_ty, &v.name.name, Vec::new());
            let cond = self.binary(
                BinOp::Eq,
                self.mcall(self.ident(&stag), "view", Vec::new()),
                self.str_lit(wire),
            );
            str_stmts.push(self.stmt_expr(self.ex(ExprKind::If {
                cond: Box::new(cond),
                then: self.block(vec![
                    self.stmt_return(Some(self.result_ok(target_ty.clone(), ctor))),
                ]),
                else_branch: None,
            })));
        }
        str_stmts.push(self.stmt_return(Some(self.result_err(
            target_ty.clone(),
            self.decode_error_expr("UnknownVariant", "unknown unit enum variant", ""),
        ))));
        stmts.push(self.stmt_expr(self.ex(ExprKind::If {
            cond: Box::new(self.mcall(self.ident("decoder"), "is_str", Vec::new())),
            then: self.block(str_stmts),
            else_branch: None,
        })));

        // Object branch: `{ "<variant>": <payload> }`.
        let bcall = self.mcall(self.ident("decoder"), "begin_map", Vec::new());
        self.guard_ok(bcall, None, &target_ty, None, &mut stmts);
        let optk = self.fresh("vk");
        let nk = self.mcall(self.ident("decoder"), "next_key", Vec::new());
        self.guard_ok(nk, Some(&optk), &target_ty, None, &mut stmts);
        let vtag = self.fresh("vtag");
        stmts.push(Stmt {
            kind: StmtKind::GuardLet {
                pattern: self.pat_variant(&opt, "Some", vec![self.pat_bind(&vtag)]),
                scrutinee: self.ident(&optk),
                complement: None,
                else_body: self.block(vec![self.stmt_return(Some(self.result_err(
                    target_ty.clone(),
                    self.decode_error_expr("UnknownVariant", "empty object for enum variant", ""),
                )))]),
                mutable: false,
            },
            span: self.span,
        });
        for v in &e.variants {
            if v.payload.is_empty() {
                continue;
            }
            let wire = attr_str(&v.attributes, "rename").unwrap_or(&v.name.name);
            let mut v_stmts = Vec::new();
            let ctor = self.decode_variant_payload(e, v, &target_ty, Some(wire), &mut v_stmts);
            let ecall = self.mcall(self.ident("decoder"), "end_map", Vec::new());
            self.guard_ok(ecall, None, &target_ty, None, &mut v_stmts);
            v_stmts.push(self.stmt_return(Some(self.result_ok(target_ty.clone(), ctor))));
            let cond = self.binary(
                BinOp::Eq,
                self.mcall(self.ident(&vtag), "view", Vec::new()),
                self.str_lit(wire),
            );
            stmts.push(self.stmt_expr(self.ex(ExprKind::If {
                cond: Box::new(cond),
                then: self.block(v_stmts),
                else_branch: None,
            })));
        }
        stmts.push(self.stmt_return(Some(self.result_err(
            target_ty.clone(),
            self.decode_error_expr("UnknownVariant", "unknown enum variant", ""),
        ))));
        self.decode_method(target_ty, stmts)
    }

    fn decode_variant_payload(
        &mut self,
        e: &EnumDecl,
        v: &EnumVariant,
        target_ty: &Type,
        path_seg: Option<&str>,
        stmts: &mut Vec<Stmt>,
    ) -> Expr {
        if v.payload.len() == 1 {
            let p0 = self.emit_decode_val(
                &v.payload[0],
                target_ty,
                path_seg,
                &e.name.name,
                &v.name.name,
                stmts,
            );
            return self.enum_ctor(e, target_ty, &v.name.name, vec![self.ident(&p0)]);
        }
        let bcall = self.mcall(self.ident("decoder"), "begin_seq", Vec::new());
        self.guard_ok(bcall, None, target_ty, path_seg, stmts);
        let mut args = Vec::with_capacity(v.payload.len());
        for pty in &v.payload {
            let pv = self.emit_decode_val(pty, target_ty, path_seg, &e.name.name, &v.name.name, stmts);
            args.push(self.ident(&pv));
        }
        let ecall = self.mcall(self.ident("decoder"), "end_seq", Vec::new());
        self.guard_ok(ecall, None, target_ty, path_seg, stmts);
        self.enum_ctor(e, target_ty, &v.name.name, args)
    }

    fn enum_ctor(&self, e: &EnumDecl, target_ty: &Type, variant: &str, args: Vec<Expr>) -> Expr {
        match &target_ty.kind {
            TypeKind::Generic { name, args: targs } => {
                self.generic_assoc_call(name, targs.clone(), variant, args)
            }
            _ => {
                if args.is_empty() {
                    self.path2(&e.name.name, variant)
                } else {
                    self.assoc_call(&e.name.name, variant, args)
                }
            }
        }
    }

    fn synth_enum_schema(&mut self, e: &EnumDecl) -> Method {
        let mut stmts = Vec::new();
        let doc = attr_str(&e.attributes, "doc").unwrap_or("");
        let tag_key = attr_str(&e.attributes, "tag");
        let payload_free = e.variants.iter().all(|v| v.payload.is_empty());

        if payload_free && tag_key.is_none() {
            stmts.push(self.stmt_expr(self.mcall(
                self.ident("builder"),
                "string_enum_begin",
                vec![self.str_lit(leaf_name(&e.name.name)), self.str_lit(doc)],
            )));
            for v in &e.variants {
                let wire = attr_str(&v.attributes, "rename").unwrap_or(&v.name.name);
                stmts.push(self.stmt_expr(self.mcall(
                    self.ident("builder"),
                    "string_enum_variant",
                    vec![self.str_lit(wire)],
                )));
            }
            stmts.push(self.stmt_expr(self.mcall(
                self.ident("builder"),
                "string_enum_end",
                Vec::new(),
            )));
            return self.schema_method(stmts);
        }

        stmts.push(self.stmt_expr(self.mcall(
            self.ident("builder"),
            "one_of_begin",
            vec![self.str_lit(leaf_name(&e.name.name)), self.str_lit(doc)],
        )));
        for v in &e.variants {
            let wire = attr_str(&v.attributes, "rename").unwrap_or(&v.name.name);
            let vdoc = attr_str(&v.attributes, "doc").unwrap_or("");
            stmts.push(self.stmt_expr(self.mcall(
                self.ident("builder"),
                "one_of_branch_begin",
                Vec::new(),
            )));
            if let Some(tk) = tag_key {
                stmts.push(self.stmt_expr(self.mcall(
                    self.ident("builder"),
                    "object_begin",
                    vec![self.str_lit(wire), self.str_lit(vdoc)],
                )));
                stmts.push(self.stmt_expr(self.mcall(
                    self.ident("builder"),
                    "field_begin",
                    vec![self.str_lit(tk), self.bool_lit(true), self.str_lit("")],
                )));
                stmts.push(self.stmt_expr(self.mcall(
                    self.ident("builder"),
                    "const_string",
                    vec![self.str_lit(wire)],
                )));
                stmts.push(self.stmt_expr(self.mcall(
                    self.ident("builder"),
                    "field_end",
                    Vec::new(),
                )));
                if !v.payload.is_empty() {
                    stmts.push(self.stmt_expr(self.mcall(
                        self.ident("builder"),
                        "field_begin",
                        vec![self.str_lit("value"), self.bool_lit(true), self.str_lit("")],
                    )));
                    if v.payload.len() == 1 {
                        self.emit_schema_ty(&v.payload[0], &e.name.name, &v.name.name, &mut stmts);
                    } else {
                        stmts.push(self.stmt_expr(self.mcall(
                            self.ident("builder"),
                            "array_begin",
                            Vec::new(),
                        )));
                        stmts.push(self.stmt_expr(self.mcall(
                            self.ident("builder"),
                            "any_value",
                            Vec::new(),
                        )));
                        stmts.push(self.stmt_expr(self.mcall(
                            self.ident("builder"),
                            "array_end",
                            Vec::new(),
                        )));
                    }
                    stmts.push(self.stmt_expr(self.mcall(
                        self.ident("builder"),
                        "field_end",
                        Vec::new(),
                    )));
                }
                stmts.push(self.stmt_expr(self.mcall(
                    self.ident("builder"),
                    "object_end",
                    Vec::new(),
                )));
            } else if v.payload.is_empty() {
                stmts.push(self.stmt_expr(self.mcall(
                    self.ident("builder"),
                    "const_string",
                    vec![self.str_lit(wire)],
                )));
            } else {
                stmts.push(self.stmt_expr(self.mcall(
                    self.ident("builder"),
                    "object_begin",
                    vec![self.str_lit(wire), self.str_lit(vdoc)],
                )));
                stmts.push(self.stmt_expr(self.mcall(
                    self.ident("builder"),
                    "field_begin",
                    vec![self.str_lit(wire), self.bool_lit(true), self.str_lit(vdoc)],
                )));
                if v.payload.len() == 1 {
                    self.emit_schema_ty(&v.payload[0], &e.name.name, &v.name.name, &mut stmts);
                } else {
                    stmts.push(self.stmt_expr(self.mcall(
                        self.ident("builder"),
                        "array_begin",
                        Vec::new(),
                    )));
                    stmts.push(self.stmt_expr(self.mcall(
                        self.ident("builder"),
                        "any_value",
                        Vec::new(),
                    )));
                    stmts.push(self.stmt_expr(self.mcall(
                        self.ident("builder"),
                        "array_end",
                        Vec::new(),
                    )));
                }
                stmts.push(self.stmt_expr(self.mcall(
                    self.ident("builder"),
                    "field_end",
                    Vec::new(),
                )));
                stmts.push(self.stmt_expr(self.mcall(
                    self.ident("builder"),
                    "object_end",
                    Vec::new(),
                )));
            }
            stmts.push(self.stmt_expr(self.mcall(
                self.ident("builder"),
                "one_of_branch_end",
                Vec::new(),
            )));
        }
        stmts.push(self.stmt_expr(self.mcall(
            self.ident("builder"),
            "one_of_end",
            Vec::new(),
        )));
        self.schema_method(stmts)
    }

    // ───────────────────── method wrappers ─────────────────────

    fn ref_param(&self, name: &str, ty: Type) -> Param {
        Param {
            name: self.id(name),
            ty,
            is_ref: true,
            is_take: false,
            restrict: false,
            default: None,
            span: self.span,
        }
    }

    fn encode_method(&self, stmts: Vec<Stmt>) -> Method {
        Method {
            name: self.id("encode"),
            generic_params: Vec::new(),
            receiver: Some(Receiver::Read),
            params: vec![self.ref_param("encoder", self.env.encoder_ty.clone().unwrap())],
            return_type: self.env.status_ty.clone(),
            body: self.block(stmts),
            is_declaration: false,
            span: self.span,
            is_export: false,
            attributes: Vec::new(),
            is_async: false,
            is_gen: false,
        }
    }

    fn decode_method(&self, target_ty: Type, stmts: Vec<Stmt>) -> Method {
        let err_ty = self.env.decode_err_ty.clone().unwrap();
        let ret_ty = self.generic_ty(&self.env.result_name, vec![target_ty, err_ty]);
        Method {
            name: self.id("decode"),
            generic_params: Vec::new(),
            receiver: None,
            params: vec![self.ref_param("decoder", self.env.decoder_ty.clone().unwrap())],
            return_type: Some(ret_ty),
            body: self.block(stmts),
            is_declaration: false,
            span: self.span,
            is_export: false,
            attributes: Vec::new(),
            is_async: false,
            is_gen: false,
        }
    }

    fn schema_method(&self, stmts: Vec<Stmt>) -> Method {
        Method {
            name: self.id("schema"),
            generic_params: Vec::new(),
            receiver: None,
            params: vec![self.ref_param("builder", self.env.schema_builder_ty.clone().unwrap())],
            return_type: None,
            body: self.block(stmts),
            is_declaration: false,
            span: self.span,
            is_export: false,
            attributes: Vec::new(),
            is_async: false,
            is_gen: false,
        }
    }
}

/// Attempt to expand an empty `impl Target: codec::{Encode, Decode, Schema} {}`.
/// Returns `Ok(Some(method))` on success, `Ok(None)` if target/env isn't a codec
/// derive, or `Err(messages)` for `E0920` diagnostics.
pub(crate) fn try_expand_codec_derive(
    env: &CodecEnv,
    kind: CodecKind,
    b: &ImplBlock,
    span: Span,
) -> Result<Option<Method>, Vec<(String, Span)>> {
    // Check that the required codec interface signatures were discovered.
    match kind {
        CodecKind::Encode => {
            if env.encoder_ty.is_none() || env.status_ty.is_none() || env.status_name.is_empty() {
                return Ok(None);
            }
        }
        CodecKind::Decode => {
            if env.decoder_ty.is_none()
                || env.decode_err_ty.is_none()
                || env.result_name.is_empty()
                || env.lang_option.is_none()
            {
                return Ok(None);
            }
        }
        CodecKind::Schema => {
            if env.schema_builder_ty.is_none() {
                return Ok(None);
            }
        }
    }

    let target_ty = if b.target_generic_params.is_empty() {
        Type {
            kind: TypeKind::Path(b.target.name.clone()),
            span,
        }
    } else {
        Type {
            kind: TypeKind::Generic {
                name: b.target.name.clone(),
                args: b
                    .target_generic_params
                    .iter()
                    .map(|gp| Type {
                        kind: TypeKind::Path(gp.name.name.clone()),
                        span,
                    })
                    .collect(),
            },
            span,
        }
    };

    let mut builder = Builder::new(env, span);
    let method = if let Some(s) = env.structs.get(&b.target.name) {
        match kind {
            CodecKind::Encode => builder.synth_struct_encode(s),
            CodecKind::Decode => builder.synth_struct_decode(s, target_ty),
            CodecKind::Schema => builder.synth_struct_schema(s),
        }
    } else if let Some(e) = env.enums.get(&b.target.name) {
        match kind {
            CodecKind::Encode => builder.synth_enum_encode(e),
            CodecKind::Decode => builder.synth_enum_decode(e, target_ty),
            CodecKind::Schema => builder.synth_enum_schema(e),
        }
    } else {
        return Ok(None);
    };

    if !builder.errors.is_empty() {
        return Err(builder.errors);
    }
    Ok(Some(method))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use crate::ast::{ImplBlock, ItemKind, Program};
    use crate::attrs;
    use crate::diagnostics::Diagnostic;
    use crate::lexer;
    use crate::lower;
    use crate::parser;

    const MINI_CODEC_PRELUDE: &str = r#"
        enum Status { Ok, InvalidInput }

        #[lang("option")]
        enum Option[T] { Some(T), None }

        enum Result[T, E] { Ok(T), Err(E) }

        #[lang("string")]
        struct Text { p: *u8, n: usize }

        enum DecodeErrorCode { UnexpectedType, MissingField, UnknownVariant, InvalidValue, Overflow, Syntax }
        struct DecodeError { code: DecodeErrorCode }
        impl DecodeError {
            fn new(code: DecodeErrorCode, message: str, path: str = "") -> DecodeError {
                return DecodeError { code: code };
            }
            fn with_path(take this, segment: str) -> DecodeError { return this; }
        }

        enum SchemaPrimitive { Null, Bool, Integer, Number, String }

        struct Encoder { p: *u8 }
        struct Decoder { p: *u8 }
        struct SchemaBuilder { p: *u8 }

        #[lang("encode")]
        interface Encode {
            fn encode(this, ref encoder: Encoder) -> Status;
        }
        #[lang("decode")]
        interface Decode {
            fn decode(ref decoder: Decoder) -> Result[This, DecodeError];
        }
        #[lang("schema")]
        interface Schema {
            fn schema(ref builder: SchemaBuilder);
        }
    "#;

    fn run_lower(src: &str) -> (Program, Vec<Diagnostic>) {
        let full = format!("{MINI_CODEC_PRELUDE}\n{src}");
        let file = PathBuf::from("codec_test.cplus");
        let tokens = lexer::tokenize(&full).unwrap_or_else(|e| panic!("lex failed: {e:?}"));
        let mut prog = parser::parse(tokens).unwrap_or_else(|e| panic!("parse failed: {e:?}"));
        let mut diags = attrs::check(&prog, file.clone(), &full);
        diags.extend(lower::lower(&mut prog, &file, &full));
        (prog, diags)
    }

    fn find_impl<'a>(prog: &'a Program, target: &str, iface: &str) -> &'a ImplBlock {
        prog.items
            .iter()
            .find_map(|it| match &it.kind {
                ItemKind::Impl(b)
                    if b.target.name == target
                        && b.interface_name.as_ref().map(|i| i.name.as_str()) == Some(iface) =>
                {
                    Some(b)
                }
                _ => None,
            })
            .unwrap_or_else(|| panic!("missing impl {target}: {iface}"))
    }

    #[test]
    fn derives_encode_decode_schema_for_structs_and_enums() {
        let (prog, diags) = run_lower(
            r#"
            enum Color {
                #[rename("red")]
                Red,
                Blue,
            }
            impl Color: Encode {}
            impl Color: Decode {}
            impl Color: Schema {}

            #[tag("kind")]
            enum Event {
                Ping,
                Data(i64),
            }
            impl Event: Encode {}
            impl Event: Decode {}
            impl Event: Schema {}

            #[doc("Demo request")]
            struct Req {
                #[rename("req_id")]
                #[doc("Unique id")]
                id: i64,
                color: Color,
                note: Option[Text],
                #[default]
                retries: i32,
                #[skip]
                _raw: *u8,
            }
            impl Req: Encode {}
            impl Req: Decode {}
            impl Req: Schema {}
            "#,
        );
        assert!(diags.is_empty(), "unexpected diagnostics: {diags:#?}");
        for (target, iface, method) in [
            ("Color", "Encode", "encode"),
            ("Color", "Decode", "decode"),
            ("Color", "Schema", "schema"),
            ("Event", "Encode", "encode"),
            ("Event", "Decode", "decode"),
            ("Event", "Schema", "schema"),
            ("Req", "Encode", "encode"),
            ("Req", "Decode", "decode"),
            ("Req", "Schema", "schema"),
        ] {
            let imp = find_impl(&prog, target, iface);
            assert_eq!(imp.methods.len(), 1, "{target}: {iface} not synthesized");
            assert_eq!(imp.methods[0].name.name, method);
        }
    }

    #[test]
    fn rejects_raw_pointer_field_without_skip_e0920() {
        let (_prog, diags) = run_lower(
            r#"
            struct Bad { ptr: *u8 }
            impl Bad: Encode {}
            "#,
        );
        assert!(
            diags.iter().any(|d| d.code.0 == "E0920"),
            "expected E0920 for raw pointer field, got: {diags:#?}"
        );
    }

    #[test]
    fn rejects_borrowed_str_on_decode_e0920() {
        let (_prog, diags) = run_lower(
            r#"
            struct Borrowed { label: str }
            impl Borrowed: Decode {}
            "#,
        );
        assert!(
            diags.iter().any(|d| d.code.0 == "E0920"),
            "expected E0920 for borrowed str on Decode, got: {diags:#?}"
        );
    }

    #[test]
    fn rejects_malformed_codec_attributes() {
        let (_prog, diags) = run_lower(
            r#"
            struct BadAttr {
                #[rename]
                a: i32,
                #[skip("nope")]
                b: i32,
            }
            "#,
        );
        assert!(
            diags.len() >= 2,
            "expected attribute diagnostics for malformed #[rename] and #[skip], got: {diags:#?}"
        );
    }
}
