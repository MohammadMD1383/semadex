//! 需要别的类的签名才能合成的 Lombok 成员。
//!
//! - `@Delegate` 字段：把字段类型（连同它的父类型，`Object` 除外）的公开实例方法转发到本类。
//!
//! （`@SuperBuilder` 的子类构建器直接继承父类的构建器，不需要在这里补成员。）
//!
//! 合成出来的签名里的类型都换成已解析的二进制名（[`TypeRef::Class`]），因为它们来自别的类，
//! 在本类的作用域里按源码写法解析未必能找到。

use std::cell::RefCell;

use base_db::Db;
use rustc_hash::FxHashMap;

use crate::{
    class_header,
    data::{ClassData, MethodData, Modifiers, Name, ParamData, TypeParamData, TypeRef},
    index::class_data,
    outer_class,
    resolver::{resolve_type_ref_to_class, TypeScope},
    ClassId, WildcardBound,
};

thread_local! {
    /// 正在展开的类。两个类互相 `@Delegate` 时，后一个不再去取前一个的签名，避免查询循环
    static EXPANDING: RefCell<Vec<ClassId>> = const { RefCell::new(Vec::new()) };
}

/// 这个类是否需要按别的类的签名补成员。
pub(crate) fn needs_expansion(data: &ClassData) -> bool {
    data.fields
        .iter()
        .any(|f| f.flags.contains(Modifiers::LOMBOK_DELEGATE))
}

pub(crate) fn expand(db: &dyn Db, id: ClassId, data: &mut ClassData) {
    let cyclic = EXPANDING.with(|stack| stack.borrow().contains(&id));
    if cyclic {
        return;
    }
    EXPANDING.with(|stack| stack.borrow_mut().push(id));
    // salsa 的取消以 panic 展开，展开时也要出栈
    struct PopOnDrop;
    impl Drop for PopOnDrop {
        fn drop(&mut self) {
            EXPANDING.with(|stack| {
                stack.borrow_mut().pop();
            });
        }
    }
    let _guard = PopOnDrop;
    add_delegates(db, id, data);
}

fn is_expanding(class: ClassId) -> bool {
    EXPANDING.with(|stack| stack.borrow().contains(&class))
}

/// 类里是否已有擦除后签名相同的方法；和 Lombok 一样，只有这时才不转发。类型解析不出来的形参
/// 比不了，按相同处理。`class_params` 是类自己的类型参数。
fn has_method(
    methods: &[MethodData],
    scope: &mut Absolutizer<'_>,
    class_params: &[TypeParamData],
    method: &MethodData,
) -> bool {
    methods.iter().any(|m| {
        if m.is_constructor || m.name != method.name || m.params.len() != method.params.len() {
            return false;
        }
        // 转发来的方法里类型已经解析好，手写的要先解析
        let existing = scope.method(m);
        existing.params.iter().zip(&method.params).all(|(a, b)| {
            same_erasure(
                &erasure(&a.ty, &[&existing.type_params, class_params]),
                &erasure(&b.ty, &[&method.type_params, class_params]),
            )
        })
    })
}

fn erasure(ty: &TypeRef, type_params: &[&[TypeParamData]]) -> TypeRef {
    // 类型变量擦除成第一个上界，上界又是类型变量时接着找（`<S extends T>`）；个数限住循环的上界
    let mut ty = ty;
    for _ in 0..=type_params.iter().map(|list| list.len()).sum() {
        let TypeRef::TypeVar(name) = ty else {
            break;
        };
        let Some(param) = type_params
            .iter()
            .copied()
            .flatten()
            .find(|p| p.name == *name)
        else {
            return TypeRef::Error;
        };
        match param.bounds.first() {
            Some(bound) => ty = bound,
            None => return TypeRef::class("java/lang/Object"),
        }
    }
    match ty {
        TypeRef::Class { name, .. } => TypeRef::class(name),
        TypeRef::Array(element) => TypeRef::Array(Box::new(erasure(element, type_params))),
        TypeRef::TypeVar(_) | TypeRef::Wildcard(_) | TypeRef::Intersection(_) => TypeRef::Error,
        _ => ty.clone(),
    }
}

fn same_erasure(a: &TypeRef, b: &TypeRef) -> bool {
    match (a, b) {
        (TypeRef::Error, _) | (_, TypeRef::Error) => true,
        (TypeRef::Array(a), TypeRef::Array(b)) => same_erasure(a, b),
        _ => a == b,
    }
}

/// 把类型引用里按作用域解析的部分换成二进制名。
struct Absolutizer<'a> {
    db: &'a dyn Db,
    scope: TypeScope,
    /// 类的类型参数 → 实参（缺省时为 `TypeRef::Error`）
    subst: FxHashMap<Name, TypeRef>,
    /// 方法自己的类型参数：原样保留
    method_params: Vec<Name>,
}

impl Absolutizer<'_> {
    fn type_var(&self, name: &Name) -> Option<TypeRef> {
        if self.method_params.contains(name) {
            return Some(TypeRef::TypeVar(name.clone()));
        }
        self.subst.get(name).cloned()
    }

    fn apply(&self, ty: &TypeRef) -> TypeRef {
        match ty {
            TypeRef::Path(segments) => {
                if let [segment] = segments.as_slice() {
                    if segment.args.is_empty() {
                        if let Some(var) = self.type_var(&segment.name) {
                            return var;
                        }
                    }
                }
                match resolve_type_ref_to_class(self.db, &self.scope, ty) {
                    Some(class) => TypeRef::Class {
                        name: class.binary_name(self.db),
                        args: segments
                            .last()
                            .map(|s| s.args.iter().map(|a| self.apply(a)).collect())
                            .unwrap_or_default(),
                    },
                    None => TypeRef::Error,
                }
            }
            TypeRef::TypeVar(name) => self.type_var(name).unwrap_or(TypeRef::Error),
            TypeRef::Class { name, args } => TypeRef::Class {
                name: name.clone(),
                args: args.iter().map(|a| self.apply(a)).collect(),
            },
            TypeRef::Array(element) => TypeRef::Array(Box::new(self.apply(element))),
            TypeRef::Wildcard(bound) => TypeRef::Wildcard(match bound {
                WildcardBound::Unbounded => WildcardBound::Unbounded,
                WildcardBound::Extends(b) => WildcardBound::Extends(Box::new(self.apply(b))),
                WildcardBound::Super(b) => WildcardBound::Super(Box::new(self.apply(b))),
            }),
            TypeRef::Intersection(list) => {
                TypeRef::Intersection(list.iter().map(|t| self.apply(t)).collect())
            }
            TypeRef::Primitive(_) | TypeRef::Void | TypeRef::Error => ty.clone(),
        }
    }

    /// 把别的类里的方法搬过来：签名里的类型全部解析好。
    fn method(&mut self, method: &MethodData) -> MethodData {
        self.method_params = method.type_params.iter().map(|p| p.name.clone()).collect();
        MethodData {
            name: method.name.clone(),
            is_constructor: false,
            type_params: method
                .type_params
                .iter()
                .map(|p| TypeParamData {
                    name: p.name.clone(),
                    bounds: p.bounds.iter().map(|b| self.apply(b)).collect(),
                })
                .collect(),
            params: method
                .params
                .iter()
                .map(|p| ParamData {
                    name: p.name.clone(),
                    ty: self.apply(&p.ty),
                    nullness: p.nullness,
                })
                .collect(),
            ret: self.apply(&method.ret),
            throws: method.throws.iter().map(|t| self.apply(t)).collect(),
            flags: Modifiers(Modifiers::PUBLIC | Modifiers::SYNTHETIC),
            has_body: true,
            has_default: false,
            decl: None,
        }
    }
}

/// `@Delegate` 字段转发的方法。
fn add_delegates(db: &dyn Db, id: ClassId, data: &mut ClassData) {
    let delegates: Vec<_> = data
        .fields
        .iter()
        .filter(|f| f.flags.contains(Modifiers::LOMBOK_DELEGATE))
        .map(|f| {
            let filter = data.delegate_filters.iter().find(|d| d.field == f.name);
            let (types, excludes) = filter
                .map(|d| (d.types.clone(), d.excludes.clone()))
                .unwrap_or_default();
            (f.ty.clone(), types, excludes, f.decl)
        })
        .collect();
    if delegates.is_empty() {
        return;
    }
    // 本类能用的类的类型参数：自己的，加上内部类（非静态）外层的
    let mut type_params = data.type_params.clone();
    let mut is_static = data.flags.is_static();
    let mut outer = outer_class(db, id);
    while let Some(header) = outer
        .filter(|_| !is_static)
        .and_then(|c| class_header(db, c))
    {
        type_params.extend(header.type_params.iter().cloned());
        is_static = header.flags.is_static();
        outer = outer.and_then(|c| outer_class(db, c));
    }
    let mut own_scope = Absolutizer {
        db,
        scope: TypeScope::class(db, id),
        // 原样保留，由使用处的接收者代换
        subst: type_params
            .iter()
            .map(|p| (p.name.clone(), TypeRef::TypeVar(p.name.clone())))
            .collect(),
        method_params: Vec::new(),
    };
    let class_params: Vec<TypeParamData> = type_params
        .iter()
        .map(|p| TypeParamData {
            name: p.name.clone(),
            bounds: p.bounds.iter().map(|b| own_scope.apply(b)).collect(),
        })
        .collect();
    for (field_ty, types, excludes, decl) in delegates {
        // 有解析不出来的（缺依赖）就不知道转发哪些，按没写处理
        let types = if types.is_empty()
            || types
                .iter()
                .any(|ty| resolve_type_ref_to_class(db, &own_scope.scope, ty).is_none())
        {
            vec![field_ty]
        } else {
            types
        };
        let mut excluded = Vec::new();
        for ty in &excludes {
            excluded.extend(public_methods(id, &own_scope, &class_params, ty));
        }
        for ty in &types {
            for mut method in public_methods(id, &own_scope, &class_params, ty) {
                if has_method(&excluded, &mut own_scope, &class_params, &method)
                    || has_method(&data.methods, &mut own_scope, &class_params, &method)
                {
                    continue;
                }
                method.decl = decl;
                data.methods.push(method);
            }
        }
    }
}

/// 类型 `ty`（写在类 `id` 里）和它的父类型的公开实例方法，类型参数换成 `ty` 的实参；
/// 原始类型（包括 `Foo.class` 写的泛型类）的方法是擦除后的签名。
fn public_methods(
    id: ClassId,
    own_scope: &Absolutizer<'_>,
    class_params: &[TypeParamData],
    ty: &TypeRef,
) -> Vec<MethodData> {
    let db = own_scope.db;
    let mut methods = Vec::new();
    let Some(target) = resolve_type_ref_to_class(db, &own_scope.scope, ty) else {
        return methods;
    };
    let args = match own_scope.apply(ty) {
        TypeRef::Class { args, .. } => args,
        _ => Vec::new(),
    };
    // 广度优先，每个类带着子类型给出的类型实参
    let mut classes = vec![(target, args)];
    let mut next = 0;
    while let Some((class, args)) = classes.get(next).cloned() {
        next += 1;
        let binary = class.binary_name(db);
        if binary == "java/lang/Object" || class == id || is_expanding(class) {
            continue;
        }
        let Some(source) = class_data(db, class) else {
            continue;
        };
        let raw = args.is_empty() && !source.type_params.is_empty();
        let subst = source
            .type_params
            .iter()
            .enumerate()
            .map(|(idx, p)| {
                let arg = if raw {
                    TypeRef::TypeVar(p.name.clone())
                } else {
                    args.get(idx).cloned().unwrap_or(TypeRef::Error)
                };
                (p.name.clone(), arg)
            })
            .collect();
        let mut absolutizer = Absolutizer {
            db,
            scope: TypeScope::class_header(db, class),
            subst,
            method_params: Vec::new(),
        };
        let raw_params: Option<Vec<TypeParamData>> = raw.then(|| {
            source
                .type_params
                .iter()
                .map(|p| TypeParamData {
                    name: p.name.clone(),
                    bounds: p.bounds.iter().map(|b| absolutizer.apply(b)).collect(),
                })
                .collect()
        });
        for sup in source.superclass.iter().chain(&source.interfaces) {
            let (Some(class), TypeRef::Class { mut args, .. }) = (
                resolve_type_ref_to_class(db, &absolutizer.scope, sup),
                absolutizer.apply(sup),
            ) else {
                continue;
            };
            if raw {
                args.clear();
            }
            for arg in &mut args {
                if matches!(arg, TypeRef::Wildcard(_)) {
                    *arg = TypeRef::Error;
                }
            }
            if classes.iter().all(|(c, _)| *c != class) {
                classes.push((class, args));
            }
        }
        absolutizer.scope = TypeScope::class(db, class);
        for method in source.methods.iter() {
            let skip = method.is_constructor
                || method.flags.is_static()
                || method.flags.visibility() != crate::Visibility::Public
                || (method.flags.contains(Modifiers::SYNTHETIC) && !source.is_source);
            if skip {
                continue;
            }
            if let Some(raw_params) = &raw_params {
                let mut method = absolutizer.method(method);
                let type_params = std::mem::take(&mut method.type_params);
                let erase = |ty: &mut TypeRef| *ty = erasure(ty, &[&type_params, raw_params]);
                method.params.iter_mut().for_each(|p| erase(&mut p.ty));
                method.throws.iter_mut().for_each(erase);
                erase(&mut method.ret);
                methods.push(method);
                continue;
            }
            // 方法的类型参数和本类的同名时，代换进去的类型变量会指错，按未知处理
            let captured = method
                .type_params
                .iter()
                .any(|p| class_params.iter().any(|c| c.name == p.name));
            let forwarded = if captured {
                let unknown = absolutizer
                    .subst
                    .keys()
                    .map(|name| (name.clone(), TypeRef::Error))
                    .collect();
                let known = std::mem::replace(&mut absolutizer.subst, unknown);
                let forwarded = absolutizer.method(method);
                absolutizer.subst = known;
                forwarded
            } else {
                absolutizer.method(method)
            };
            methods.push(forwarded);
        }
    }
    methods
}
