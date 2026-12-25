use super::{parse, JoinPointContext, Pointcut, PointcutError, Pointcuts};

/// 假的连接点上下文：匹配逻辑不碰数据库，测试只需要这些字段。
#[derive(Clone)]
struct Fake {
    ty: String,
    method: String,
    params: Vec<String>,
    return_type: String,
    modifiers: Vec<String>,
    method_annotations: Vec<String>,
    type_annotations: Vec<String>,
    subtypes: Vec<(String, String)>,
}

impl Fake {
    fn new(ty: &str, method: &str) -> Fake {
        Fake {
            ty: ty.to_string(),
            method: method.to_string(),
            params: Vec::new(),
            return_type: "void".to_string(),
            modifiers: vec!["public".to_string()],
            method_annotations: Vec::new(),
            type_annotations: Vec::new(),
            subtypes: Vec::new(),
        }
    }

    fn params(mut self, params: &[&str]) -> Fake {
        self.params = params.iter().map(|p| p.to_string()).collect();
        self
    }

    fn returns(mut self, ty: &str) -> Fake {
        self.return_type = ty.to_string();
        self
    }

    fn modifiers(mut self, modifiers: &[&str]) -> Fake {
        self.modifiers = modifiers.iter().map(|m| m.to_string()).collect();
        self
    }

    fn method_annotation(mut self, name: &str) -> Fake {
        self.method_annotations.push(name.to_string());
        self
    }

    fn type_annotation(mut self, name: &str) -> Fake {
        self.type_annotations.push(name.to_string());
        self
    }

    fn subtype(mut self, ty: &str, base: &str) -> Fake {
        self.subtypes.push((ty.to_string(), base.to_string()));
        self
    }
}

impl JoinPointContext for Fake {
    fn declaring_type(&self) -> &str {
        &self.ty
    }

    fn method_name(&self) -> &str {
        &self.method
    }

    fn param_types(&self) -> &[String] {
        &self.params
    }

    fn return_type(&self) -> &str {
        &self.return_type
    }

    fn modifiers(&self) -> &[String] {
        &self.modifiers
    }

    fn method_annotations(&self) -> &[String] {
        &self.method_annotations
    }

    fn type_annotations(&self) -> &[String] {
        &self.type_annotations
    }

    fn is_subtype(&self, type_name: &str, of_type_name: &str) -> bool {
        type_name == of_type_name
            || self
                .subtypes
                .iter()
                .any(|(sub, base)| sub == type_name && base == of_type_name)
    }
}

fn matches(text: &str, ctx: &Fake) -> bool {
    match parse(text) {
        Ok(pointcut) => pointcut.matches(ctx),
        Err(error) => panic!("parse {text:?} failed: {error}"),
    }
}

fn parse_error(text: &str) -> PointcutError {
    match parse(text) {
        Ok(pointcut) => panic!("expected an error for {text:?}, got {pointcut:?}"),
        Err(error) => error,
    }
}

fn scoped(text: &str, scopes: &[&str]) -> Pointcut {
    let scopes: Vec<String> = scopes.iter().map(|s| s.to_string()).collect();
    parse(text).unwrap().with_scopes(&scopes)
}

#[test]
fn simple_names_are_looked_up_in_the_scope_packages_only() {
    let scopes = ["com.example.aspect", "java.lang"];
    // 和切面同包的注解匹配，import 进来的别的包里的同名注解不匹配
    let pointcut = scoped("@annotation(Logged)", &scopes);
    assert!(pointcut.matches(
        &Fake::new("com.example.Checkout", "m").method_annotation("com.example.aspect.Logged")
    ));
    assert!(!pointcut
        .matches(&Fake::new("com.example.Checkout", "m").method_annotation("com.example.Logged")));

    let pointcut = scoped("within(Checkout)", &scopes);
    assert!(pointcut.matches(&Fake::new("com.example.aspect.Checkout", "m")));
    assert!(!pointcut.matches(&Fake::new("com.example.Checkout", "m")));

    // 单段通配也只在作用域里：`*Service` 不匹配别的包里的 `OrderService`
    let pointcut = scoped("execution(* *Service.*(..))", &scopes);
    assert!(pointcut.matches(&Fake::new("com.example.aspect.OrderService", "m")));
    assert!(!pointcut.matches(&Fake::new("com.example.service.OrderService", "m")));
    // 单独的 `*` 匹配任何类型
    assert!(scoped("execution(* *.m(..))", &scopes)
        .matches(&Fake::new("com.example.service.OrderService", "m")));

    // `java.lang` 里的类型和基本类型
    let pointcut = scoped("execution(String *(int, String))", &scopes);
    assert!(pointcut.matches(
        &Fake::new("com.example.A", "m")
            .returns("java.lang.String")
            .params(&["int", "java.lang.String"])
    ));
    assert!(!pointcut.matches(
        &Fake::new("com.example.A", "m")
            .returns("com.example.String")
            .params(&["int", "java.lang.String"])
    ));

    // 带点的名字不受作用域影响
    let pointcut = scoped("within(com.example.Checkout)", &scopes);
    assert!(pointcut.matches(&Fake::new("com.example.Checkout", "m")));

    // `+` 的基类型按作用域补全包名
    let pointcut = scoped("within(Service+)", &scopes);
    let impl_ = Fake::new("com.example.OrderService", "m")
        .subtype("com.example.OrderService", "com.example.aspect.Service");
    assert!(pointcut.matches(&impl_));
    let other = Fake::new("com.example.OrderService", "m")
        .subtype("com.example.OrderService", "com.example.Service");
    assert!(!pointcut.matches(&other));
}

#[test]
fn and_binds_tighter_than_or() {
    let pointcut = "execution(* a()) || execution(* b()) && within(com.example.Wanted)";
    assert!(matches(pointcut, &Fake::new("com.example.Other", "a")));
    assert!(!matches(pointcut, &Fake::new("com.example.Other", "b")));
    assert!(matches(pointcut, &Fake::new("com.example.Wanted", "b")));
    assert!(matches(pointcut, &Fake::new("com.example.Wanted", "a")));

    let pointcut = parse("execution(* a()) && execution(* b()) || within(com.example.C)").unwrap();
    assert!(matches!(pointcut, Pointcut::Or(..)));
}

#[test]
fn not_parentheses_and_whitespace() {
    let pointcut = " ! ( execution ( *\n a ( ) ) \n || execution(* b()) ) ";
    assert!(!matches(pointcut, &Fake::new("com.example.Foo", "a")));
    assert!(!matches(pointcut, &Fake::new("com.example.Foo", "b")));
    assert!(matches(pointcut, &Fake::new("com.example.Foo", "c")));

    let pointcut = "!execution(* a()) && within(com.example.Foo)";
    assert!(matches(pointcut, &Fake::new("com.example.Foo", "b")));
    assert!(!matches(pointcut, &Fake::new("com.example.Foo", "a")));

    assert!(matches!(
        parse("!execution(* a())").unwrap(),
        Pointcut::Not(..)
    ));
}

const UNSUPPORTED: &[&str] = &[
    "args",
    "this",
    "target",
    "bean",
    "cflow",
    "cflowbelow",
    "if",
    "@args",
    "@target",
    "@this",
    "call",
    "get",
    "set",
    "initialization",
    "staticinitialization",
    "preinitialization",
    "handler",
    "adviceexecution",
    "withincode",
    "@withincode",
];

#[test]
fn unsupported_designators_are_errors() {
    for name in UNSUPPORTED {
        let text = format!("{name}(com.example.Foo)");
        match parse_error(&text) {
            PointcutError::UnsupportedDesignator(found) => {
                assert_eq!(&found, name, "{text}");
            }
            error => panic!("{text}: expected UnsupportedDesignator, got {error:?}"),
        }
    }
}

#[test]
fn unknown_designator_with_arguments_is_an_error() {
    match parse_error("frobnicate(com.example.Foo)") {
        PointcutError::UnsupportedDesignator(found) => assert_eq!(found, "frobnicate"),
        error => panic!("expected UnsupportedDesignator, got {error:?}"),
    }
}

#[test]
fn unsupported_designator_anywhere_rejects_the_whole_expression() {
    for text in [
        "execution(* *(..)) || bean(orderService)",
        "execution(* *(..)) && !args(com.example.Foo)",
        "!(within(com.example.Foo) && cflow(execution(* *(..))))",
    ] {
        match parse_error(text) {
            PointcutError::UnsupportedDesignator(_) => {}
            error => panic!("{text}: expected UnsupportedDesignator, got {error:?}"),
        }
    }
}

#[test]
fn malformed_expressions() {
    for text in [
        "",
        "   ",
        "execution(* *(..)",
        "execution(* *(..)))",
        "()",
        "execution(* *(..)) &&",
        "&& execution(* *(..))",
        "execution(* *(..)) ||",
        "!",
        "within()",
        "execution()",
        "@annotation()",
        "@within()",
        "@annotation",
        "execution(* *(..)) execution(* *(..))",
        "within(com.example.Foo",
        "execution(* *(..)) | within(com.example.Foo)",
        "execution(* *(..)) & within(com.example.Foo)",
        "execution(public void *)",
        "execution(void Foo.)",
        "execution(void .foo(..))",
        "execution(* *(,))",
        "execution(* *(..) throws)",
        "execution(* *(..) throwing java.io.IOException)",
    ] {
        assert!(
            matches!(parse(text), Err(PointcutError::Malformed { .. })),
            "{text}: {:?}",
            parse(text)
        );
    }
}

#[test]
fn execution_type_and_method_wildcards() {
    let pointcut = "execution(* com.example..*Service.*(..))";
    let service =
        Fake::new("com.example.shop.CheckoutService", "pay").params(&["java.lang.String"]);
    assert!(matches(pointcut, &service));
    assert!(matches(
        pointcut,
        &Fake::new("com.example.CheckoutService", "pay")
    ));
    assert!(!matches(
        pointcut,
        &Fake::new("com.example.shop.Checkout", "pay")
    ));
    assert!(!matches(
        pointcut,
        &Fake::new("org.example.shop.CheckoutService", "pay")
    ));

    let pointcut = "execution(void com.example.shop.Checkout.checkout(*))";
    let checkout = Fake::new("com.example.shop.Checkout", "checkout").params(&["int"]);
    assert!(matches(pointcut, &checkout));
    assert!(!matches(
        pointcut,
        &Fake::new("com.example.shop.Checkout", "checkout")
    ));
    assert!(!matches(
        pointcut,
        &Fake::new("com.example.shop.Checkout", "checkout").params(&["int", "int"])
    ));
    assert!(!matches(
        pointcut,
        &Fake::new("com.example.shop.Checkout", "refund").params(&["int"])
    ));

    assert!(matches(
        "execution(* *(..))",
        &Fake::new("anything.Anything", "whatever")
    ));

    let pointcut = "execution(* com.example.*.save(..))";
    assert!(matches(
        pointcut,
        &Fake::new("com.example.OrderService", "save")
    ));
    assert!(!matches(
        pointcut,
        &Fake::new("com.example.shop.OrderService", "save")
    ));
}

#[test]
fn execution_matches_modifiers_and_return_type() {
    let ctx = Fake::new("com.example.Foo", "bar")
        .returns("java.lang.String")
        .modifiers(&["public", "static", "final"]);
    assert!(matches(
        "execution(public static final java.lang.String com.example.Foo.bar(..) \
         throws java.io.IOException, java.sql.SQLException)",
        &ctx
    ));
    assert!(!matches("execution(void com.example.Foo.bar(..))", &ctx));
    assert!(matches("execution(* com.example.Foo.bar(..))", &ctx));

    // `public` 不匹配 protected 和包私有的方法
    let pointcut = "execution(public * com.example..*.*(..))";
    assert!(matches(pointcut, &Fake::new("com.example.Foo", "a")));
    assert!(!matches(
        pointcut,
        &Fake::new("com.example.Foo", "a").modifiers(&["protected"])
    ));
    assert!(!matches(
        pointcut,
        &Fake::new("com.example.Foo", "a").modifiers(&[])
    ));

    // 返回类型 `void` 不匹配有返回值的方法
    let pointcut = "execution(void com.example..*.set*(..))";
    assert!(matches(pointcut, &Fake::new("com.example.Foo", "setName")));
    assert!(!matches(
        pointcut,
        &Fake::new("com.example.Foo", "setName").returns("com.example.Foo")
    ));
}

#[test]
fn execution_declaring_type_ending_in_ellipsis() {
    // `com.example.service..*(..)`：service 包及子包里任意类型的任意方法
    let pointcut = "execution(* com.example.service..*(..))";
    assert!(matches(pointcut, &Fake::new("com.example.service.A", "m")));
    assert!(matches(
        pointcut,
        &Fake::new("com.example.service.sub.B", "m")
    ));
    assert!(!matches(pointcut, &Fake::new("com.example.web.C", "m")));
}

#[test]
fn execution_subtype_plus() {
    let pointcut = "execution(* com.example.Base+.doIt(..))";
    assert!(matches(pointcut, &Fake::new("com.example.Base", "doIt")));
    assert!(matches(
        pointcut,
        &Fake::new("com.example.Derived", "doIt")
            .subtype("com.example.Derived", "com.example.Base")
    ));
    assert!(!matches(pointcut, &Fake::new("com.example.Other", "doIt")));
}

#[test]
fn execution_parameter_patterns() {
    let no_params = "execution(* com.example.Foo.p())";
    assert!(matches(no_params, &Fake::new("com.example.Foo", "p")));
    assert!(!matches(
        no_params,
        &Fake::new("com.example.Foo", "p").params(&["java.lang.String"])
    ));

    let any_params = "execution(* com.example.Foo.p(..))";
    assert!(matches(any_params, &Fake::new("com.example.Foo", "p")));
    assert!(matches(
        any_params,
        &Fake::new("com.example.Foo", "p").params(&["int", "java.lang.String"])
    ));

    let one_any = "execution(* com.example.Foo.p(*))";
    assert!(!matches(one_any, &Fake::new("com.example.Foo", "p")));
    assert!(matches(
        one_any,
        &Fake::new("com.example.Foo", "p").params(&["int"])
    ));
    assert!(!matches(
        one_any,
        &Fake::new("com.example.Foo", "p").params(&["int", "int"])
    ));

    let string_then_any = "execution(* com.example.Foo.p(java.lang.String, ..))";
    assert!(matches(
        string_then_any,
        &Fake::new("com.example.Foo", "p").params(&["java.lang.String"])
    ));
    assert!(matches(
        string_then_any,
        &Fake::new("com.example.Foo", "p").params(&["java.lang.String", "int"])
    ));
    assert!(!matches(
        string_then_any,
        &Fake::new("com.example.Foo", "p").params(&["int"])
    ));
    assert!(!matches(
        string_then_any,
        &Fake::new("com.example.Foo", "p").params(&["int", "java.lang.String"])
    ));

    let exact = "execution(* com.example.Foo.p(java.lang.String, int))";
    assert!(matches(
        exact,
        &Fake::new("com.example.Foo", "p").params(&["java.lang.String", "int"])
    ));
    assert!(!matches(
        exact,
        &Fake::new("com.example.Foo", "p").params(&["java.lang.String"])
    ));

    // designator 括号里和逗号两侧的空白
    assert!(matches(
        "execution( * com.example.Foo.p( java.lang.String , .. ) )",
        &Fake::new("com.example.Foo", "p").params(&["java.lang.String", "int"])
    ));
}

#[test]
fn execution_array_types() {
    let array = Fake::new("app.ArrayService", "log").params(&["java.lang.String[]"]);
    assert!(matches(
        "execution(* app.ArrayService.log(java.lang.String[]))",
        &array
    ));
    assert!(matches(
        "execution(* app.ArrayService.log(String[]))",
        &array
    ));
    assert!(matches(
        "execution(* app.ArrayService.log(java.lang.String...))",
        &array
    ));
    assert!(!matches(
        "execution(* app.ArrayService.log(java.lang.String))",
        &array
    ));
    // `(*)` 是任意一个参数，数组也算；`(..)` 本来就不看类型
    assert!(matches("execution(* app.ArrayService.log(*))", &array));
    assert!(matches("execution(* app.ArrayService.log(..))", &array));

    let primitive = Fake::new("app.ArrayService", "copy").params(&["byte[]"]);
    assert!(matches(
        "execution(* app.ArrayService.copy(byte[]))",
        &primitive
    ));
    assert!(!matches(
        "execution(* app.ArrayService.copy(byte))",
        &primitive
    ));

    // 数组返回类型
    assert!(matches(
        "execution(byte[] app.ArrayService.copy(byte[]))",
        &primitive.clone().returns("byte[]")
    ));
    assert!(!matches(
        "execution(byte[] app.ArrayService.copy(byte[]))",
        &primitive
    ));
    assert!(matches(
        "execution(java.lang.String[] app.ArrayService.log(..))",
        &array.clone().returns("java.lang.String[]")
    ));

    // 多维数组按维数比较
    let matrix = Fake::new("app.ArrayService", "grid").params(&["int[][]"]);
    assert!(matches(
        "execution(* app.ArrayService.grid(int[][]))",
        &matrix
    ));
    assert!(!matches(
        "execution(* app.ArrayService.grid(int[]))",
        &matrix
    ));

    let pair = Fake::new("app.ArrayService", "mix").params(&["int", "java.lang.String[]"]);
    assert!(matches(
        "execution(* app.ArrayService.mix(int, String[]))",
        &pair
    ));
    assert!(!matches(
        "execution(* app.ArrayService.mix(int, String))",
        &pair
    ));
}

#[test]
fn within_type_patterns() {
    let pointcut = "within(com.example.service..*)";
    assert!(matches(
        pointcut,
        &Fake::new("com.example.service.OrderService", "save")
    ));
    assert!(matches(
        pointcut,
        &Fake::new("com.example.service.impl.OrderServiceImpl", "save")
    ));
    assert!(!matches(
        pointcut,
        &Fake::new("com.example.other.OrderService", "save")
    ));

    let pointcut = "within(com.example.Checkout+)";
    assert!(matches(pointcut, &Fake::new("com.example.Checkout", "pay")));
    assert!(matches(
        pointcut,
        &Fake::new("com.example.PremiumCheckout", "pay")
            .subtype("com.example.PremiumCheckout", "com.example.Checkout")
    ));
    assert!(!matches(pointcut, &Fake::new("com.example.Order", "pay")));

    // 不带点的模式只比较全限定名的最后一段
    assert!(matches(
        "within(Checkout)",
        &Fake::new("com.example.Checkout", "pay")
    ));
    assert!(!matches(
        "within(Checkout)",
        &Fake::new("com.example.PremiumCheckout", "pay")
    ));

    // 方法名不参与 within
    assert!(matches(
        pointcut,
        &Fake::new("com.example.Checkout", "anything")
    ));
}

#[test]
fn annotation_designators_match_direct_declarations() {
    let pointcut = "@annotation(com.example.Loggable)";
    let annotated =
        Fake::new("com.example.Service", "save").method_annotation("com.example.Loggable");
    assert!(matches(pointcut, &annotated));
    assert!(!matches(
        pointcut,
        &Fake::new("com.example.Service", "save").type_annotation("com.example.Loggable")
    ));
    assert!(!matches(
        pointcut,
        &Fake::new("com.example.Service", "save").method_annotation("com.example.Other")
    ));

    // 简单名和全限定名的最后一段比较，区分大小写
    assert!(matches("@annotation(Loggable)", &annotated));
    assert!(!matches("@annotation(loggable)", &annotated));
    assert!(matches("@annotation(com.example.*ggable)", &annotated));

    let pointcut = "@within(com.example.Transactional)";
    assert!(matches(
        pointcut,
        &Fake::new("com.example.Service", "save").type_annotation("com.example.Transactional")
    ));
    assert!(!matches(
        pointcut,
        &Fake::new("com.example.Service", "save").method_annotation("com.example.Transactional")
    ));

    // 直接声明：只有父类型上有注解时上下文不会报告，本切片也不去追
    assert!(!matches(
        "@within(com.example.Transactional)",
        &Fake::new("com.example.SubService", "save")
    ));

    // 把注解名写成带引号的字符串也接受；designator 括号里可以有空白
    assert!(matches("@annotation(\"com.example.Loggable\")", &annotated));
    assert!(matches("@annotation(  com.example.Loggable  )", &annotated));
}

#[test]
fn annotation_type_names_are_collected_for_integration() {
    let pointcut = parse(
        "@annotation(Logged) && (@within(com.example.Transactional) || !@annotation(com.example.*))",
    )
    .unwrap();
    assert_eq!(
        pointcut.annotation_types(),
        ["Logged", "com.example.Transactional", "com.example.*"]
    );

    // 结尾的 `+` 和数组后缀不算名字的一部分；具名引用里的名字在它自己的声明类里检查
    let pointcut = parse("@annotation(com.example.Logged[]) && named()").unwrap();
    assert_eq!(pointcut.annotation_types(), ["com.example.Logged"]);
}

fn local_env() -> Pointcuts {
    let mut env = Pointcuts::new("com.example.LoggingAspect");
    env.insert(
        "com.example.LoggingAspect",
        "logged",
        parse("execution(* com.example.Foo.bar(..))").unwrap(),
    );
    env
}

#[test]
fn local_named_reference() {
    let env = local_env();
    let pointcut = env.resolve(&parse("logged()").unwrap()).unwrap();
    assert!(pointcut.matches(&Fake::new("com.example.Foo", "bar")));
    assert!(!pointcut.matches(&Fake::new("com.example.Foo", "baz")));

    let pointcut = env
        .resolve(&parse("logged() && within(com.example.Foo)").unwrap())
        .unwrap();
    assert!(pointcut.matches(&Fake::new("com.example.Foo", "bar")));
}

#[test]
fn qualified_named_references() {
    let mut env = Pointcuts::new("com.example.LoggingAspect");
    env.insert(
        "com.example.OtherAspect",
        "inService",
        parse("within(com.example.service..*)").unwrap(),
    );
    for text in [
        "OtherAspect.inService()",
        "com.example.OtherAspect.inService()",
    ] {
        let pointcut = env.resolve(&parse(text).unwrap()).unwrap();
        assert!(
            pointcut.matches(&Fake::new("com.example.service.OrderService", "save")),
            "{text}"
        );
        assert!(
            !pointcut.matches(&Fake::new("com.example.OtherService", "save")),
            "{text}"
        );
    }
}

#[test]
fn chained_named_references() {
    let mut env = Pointcuts::new("com.example.Aspect");
    env.insert(
        "com.example.Aspect",
        "services",
        parse("within(com.example.service..*)").unwrap(),
    );
    env.insert(
        "com.example.Aspect",
        "saves",
        parse("services() && execution(* save(..))").unwrap(),
    );
    let pointcut = env.resolve(&parse("saves()").unwrap()).unwrap();
    assert!(pointcut.matches(&Fake::new("com.example.service.OrderService", "save")));
    assert!(!pointcut.matches(&Fake::new("com.example.service.OrderService", "load")));
}

#[test]
fn referenced_pointcut_resolves_its_own_local_names() {
    let mut env = Pointcuts::new("com.example.Aspect");
    env.insert(
        "com.example.OtherAspect",
        "base",
        parse("execution(* com.example.Foo.bar(..))").unwrap(),
    );
    env.insert(
        "com.example.OtherAspect",
        "both",
        parse("base() && within(com.example.Foo)").unwrap(),
    );
    let pointcut = env.resolve(&parse("OtherAspect.both()").unwrap()).unwrap();
    assert!(pointcut.matches(&Fake::new("com.example.Foo", "bar")));
}

#[test]
fn inherited_named_references_are_not_resolved() {
    // 第一个切片的限制：裸引用只在给出它的类里找，不沿继承关系查父类 / 接口。
    // 解析不到时整条 advice 丢弃（漏报，不会误报）。
    let mut env = Pointcuts::new("com.example.ChildAspect");
    env.insert(
        "com.example.BaseAspect",
        "checkout",
        parse("within(com.example.Checkout)").unwrap(),
    );
    assert!(matches!(
        env.resolve(&parse("checkout()").unwrap()),
        Err(PointcutError::UnresolvedReference(_))
    ));
    // 显式写出父类名可以解析
    assert!(env
        .resolve(&parse("BaseAspect.checkout()").unwrap())
        .is_ok());
}

#[test]
fn unresolved_named_reference_is_an_error() {
    let env = Pointcuts::new("com.example.Aspect");
    match env.resolve(&parse("missing()").unwrap()) {
        Err(PointcutError::UnresolvedReference(reference)) => {
            assert_eq!(reference, "missing()");
        }
        other => panic!("expected UnresolvedReference, got {other:?}"),
    }
    assert!(matches!(
        env.resolve(&parse("OtherAspect.missing()").unwrap()),
        Err(PointcutError::UnresolvedReference(_))
    ));
}

#[test]
fn cyclic_named_references_are_errors() {
    let mut env = Pointcuts::new("com.example.Aspect");
    env.insert("com.example.Aspect", "a", parse("b()").unwrap());
    env.insert("com.example.Aspect", "b", parse("a()").unwrap());
    assert!(matches!(
        env.resolve(&parse("a()").unwrap()),
        Err(PointcutError::CyclicReference(_))
    ));

    let mut env = Pointcuts::new("com.example.Aspect");
    env.insert("com.example.Aspect", "self", parse("self()").unwrap());
    assert!(matches!(
        env.resolve(&parse("self()").unwrap()),
        Err(PointcutError::CyclicReference(_))
    ));
}

#[test]
fn ambiguous_simple_type_reference_is_an_error() {
    let mut env = Pointcuts::new("com.example.Aspect");
    env.insert(
        "com.example.a.Aspects",
        "p",
        parse("execution(* *(..))").unwrap(),
    );
    env.insert(
        "com.example.b.Aspects",
        "p",
        parse("execution(* *(..))").unwrap(),
    );
    assert!(matches!(
        env.resolve(&parse("Aspects.p()").unwrap()),
        Err(PointcutError::AmbiguousReference(_))
    ));
    // 全限定名可以区分
    assert!(env
        .resolve(&parse("com.example.a.Aspects.p()").unwrap())
        .is_ok());
}

/// 模块文档里的示例流水线：解析 → 展开具名引用 → 匹配（文档里因为模块私有不能跑 doctest）。
#[test]
fn documented_pipeline_parses_resolves_and_matches() {
    let pointcut = parse("execution(* com.example.Checkout.*(..))").unwrap();
    let pointcut = Pointcuts::new("com.example.Aspect")
        .resolve(&pointcut)
        .unwrap();
    assert!(pointcut.matches(&Fake::new("com.example.Checkout", "pay")));
    assert!(!pointcut.matches(&Fake::new("com.example.Other", "pay")));
}
