//! semadex: changes a compiled class so that it can use private members of classes that don't know it.
//!
//! `compiled.rs` compiles code as if it were in a class of the program, where it may use what is private. The JVM does
//! not allow that to a class which is added later. So each instruction that uses such a member becomes a call of a new
//! static method in the same class, as long as the instruction was. That method runs `invokedynamic`, whose bootstrap
//! method finds the member by reflection.

use std::collections::HashMap;

use anyhow::{bail, Context};

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct Member {
    /// `demo/Main$Item`
    pub owner: String,
    pub name: String,
    pub descriptor: String,
    pub is_field: bool,
}

/// How an instruction uses a member. The numbers are those that [`LINK_SOURCE`] reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Use {
    Get = 0,
    Put = 1,
    GetStatic = 2,
    PutStatic = 3,
    Call = 4,
    CallStatic = 5,
    New = 6,
}

/// The class with the bootstrap method, for the package and the name in it.
pub(crate) fn link_source(package: &str, name: &str) -> String {
    let package = if package.is_empty() {
        String::new()
    } else {
        format!("package {package};\n")
    };
    format!("{package}final class {name} {{ {LINK_SOURCE} }}")
}

const LINK_SOURCE: &str = r#"
    static java.lang.invoke.CallSite link(java.lang.invoke.MethodHandles.Lookup lookup, String name,
            java.lang.invoke.MethodType type, Class<?> owner, int use) throws Throwable {
        Class<?>[] types = type.parameterArray();
        java.lang.invoke.MethodHandle handle = null;
        if (use == 6) {
            java.lang.reflect.Constructor<?> c = owner.getDeclaredConstructor(types);
            c.setAccessible(true);
            handle = lookup.unreflectConstructor(c);
        }
        if (use == 4) types = java.util.Arrays.copyOfRange(types, 1, types.length);
        for (Class<?> in = owner; handle == null; in = in.getSuperclass()) {
            if (in == null) throw new NoSuchMethodError(owner.getName() + "." + name);
            try {
                if (use < 4) {
                    java.lang.reflect.Field f = in.getDeclaredField(name);
                    f.setAccessible(true);
                    handle = use % 2 == 0 ? lookup.unreflectGetter(f) : lookup.unreflectSetter(f);
                } else {
                    java.lang.reflect.Method m = in.getDeclaredMethod(name, types);
                    m.setAccessible(true);
                    handle = lookup.unreflect(m);
                }
            } catch (NoSuchFieldException e) {
            } catch (NoSuchMethodException e) {
            }
        }
        return new java.lang.invoke.ConstantCallSite(handle.asType(type));
    }
"#;

const LINK_DESCRIPTOR: &str = "(Ljava/lang/invoke/MethodHandles$Lookup;Ljava/lang/String;Ljava/lang/invoke/MethodType;Ljava/lang/Class;I)Ljava/lang/invoke/CallSite;";

#[derive(Debug, Clone)]
enum Entry {
    Utf8(Vec<u8>),
    /// Tag and what follows it.
    Other(u8, Vec<u8>),
    /// Behind a `long` or `double`.
    Unused,
}

struct Reader<'a> {
    data: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, count: usize) -> anyhow::Result<&'a [u8]> {
        let bytes =
            (self.data.get(self.at..self.at + count)).context("The class file ends early")?;
        self.at += count;
        Ok(bytes)
    }
    fn u1(&mut self) -> anyhow::Result<u8> {
        Ok(self.take(1)?[0])
    }
    fn u2(&mut self) -> anyhow::Result<u16> {
        Ok(u16_at(self.take(2)?, 0))
    }
    fn u4(&mut self) -> anyhow::Result<usize> {
        let b = self.take(4)?;
        Ok(u32::from_be_bytes([b[0], b[1], b[2], b[3]]) as usize)
    }
}

fn u16_at(bytes: &[u8], at: usize) -> u16 {
    u16::from_be_bytes([bytes[at], bytes[at + 1]])
}

pub(crate) struct ClassFile {
    version: [u8; 4],
    pool: Vec<Entry>,
    /// Access, this, superclass, interfaces and fields.
    head: Vec<u8>,
    methods: Vec<Method>,
    /// Name in the pool and content.
    attributes: Vec<(u16, Vec<u8>)>,
}

struct Method {
    access: u16,
    name: u16,
    descriptor: u16,
    attributes: Vec<(u16, Vec<u8>)>,
}

impl ClassFile {
    pub fn parse(bytes: &[u8]) -> anyhow::Result<ClassFile> {
        let mut r = Reader { data: bytes, at: 4 };
        let version = r.take(4)?.try_into()?;
        let count = r.u2()?;
        let mut pool = vec![Entry::Unused];
        while pool.len() < count as usize {
            let tag = r.u1()?;
            let length = match tag {
                1 => {
                    let length = r.u2()? as usize;
                    pool.push(Entry::Utf8(r.take(length)?.to_vec()));
                    continue;
                }
                3 | 4 | 9..=12 | 17 | 18 => 4,
                5 | 6 => 8,
                7 | 8 | 16 | 19 | 20 => 2,
                15 => 3,
                _ => bail!("Unknown constant {tag} in the class file"),
            };
            pool.push(Entry::Other(tag, r.take(length)?.to_vec()));
            if length == 8 {
                pool.push(Entry::Unused);
            }
        }
        let start = r.at;
        r.take(6)?;
        let interfaces = r.u2()? as usize;
        r.take(interfaces * 2)?;
        for _ in 0..r.u2()? {
            r.take(6)?;
            attributes(&mut r)?;
        }
        let head = bytes[start..r.at].to_vec();
        let mut methods = Vec::new();
        for _ in 0..r.u2()? {
            methods.push(Method {
                access: r.u2()?,
                name: r.u2()?,
                descriptor: r.u2()?,
                attributes: attributes(&mut r)?,
            });
        }
        let attributes = attributes(&mut r)?;
        Ok(ClassFile {
            version,
            pool,
            head,
            methods,
            attributes,
        })
    }

    pub fn write(&self) -> Vec<u8> {
        let mut out = vec![0xCA, 0xFE, 0xBA, 0xBE];
        out.extend(self.version);
        out.extend((self.pool.len() as u16).to_be_bytes());
        for entry in &self.pool {
            match entry {
                Entry::Utf8(text) => {
                    out.push(1);
                    out.extend((text.len() as u16).to_be_bytes());
                    out.extend(text);
                }
                Entry::Other(tag, bytes) => {
                    out.push(*tag);
                    out.extend(bytes);
                }
                Entry::Unused => {}
            }
        }
        out.extend(&self.head);
        out.extend((self.methods.len() as u16).to_be_bytes());
        for method in &self.methods {
            for part in [method.access, method.name, method.descriptor] {
                out.extend(part.to_be_bytes());
            }
            write_attributes(&mut out, &method.attributes);
        }
        write_attributes(&mut out, &self.attributes);
        out
    }

    /// Gives a class another name wherever this one mentions it.
    pub fn rename(&mut self, from: &str, to: &str) {
        for entry in &mut self.pool {
            if let Entry::Utf8(text) = entry {
                if text == from.as_bytes() {
                    *text = to.as_bytes().to_vec();
                }
            }
        }
    }

    fn text(&self, index: u16) -> Option<&str> {
        match self.pool.get(index as usize)? {
            Entry::Utf8(text) => std::str::from_utf8(text).ok(),
            _ => None,
        }
    }

    fn class_name(&self, index: u16) -> Option<&str> {
        match self.pool.get(index as usize)? {
            Entry::Other(7, bytes) => self.text(u16_at(bytes, 0)),
            _ => None,
        }
    }

    fn superclass(&self) -> Option<&str> {
        self.class_name(u16_at(&self.head, 4))
    }

    fn member(&self, index: u16) -> Option<Member> {
        let Entry::Other(tag @ 9..=11, bytes) = self.pool.get(index as usize)? else {
            return None;
        };
        let Entry::Other(12, name_and_type) = self.pool.get(u16_at(bytes, 2) as usize)? else {
            return None;
        };
        Some(Member {
            owner: self.class_name(u16_at(bytes, 0))?.to_owned(),
            name: self.text(u16_at(name_and_type, 0))?.to_owned(),
            descriptor: self.text(u16_at(name_and_type, 2))?.to_owned(),
            is_field: *tag == 9,
        })
    }

    /// All fields and methods that the class uses.
    pub fn members(&self) -> Vec<Member> {
        (0..self.pool.len() as u16)
            .filter_map(|index| self.member(index))
            .collect()
    }

    /// The member that an `access$000` of the compiler is for, when it does nothing else.
    pub fn accessed(&self, name: &str, descriptor: &str) -> Option<(Member, Use)> {
        let method = (self.methods.iter()).find(|m| {
            self.text(m.name) == Some(name) && self.text(m.descriptor) == Some(descriptor)
        })?;
        let code = self.code(method)?;
        let this = self.class_name(u16_at(&self.head, 2))?;
        let mut found = None;
        let mut at = 0;
        while at < code.len() {
            let op = code[at];
            // A private method. Of another class, it is a call of `super`.
            let is_own = || {
                let member = self.member(u16_at(code, at + 1));
                member.is_some_and(|m| m.owner == this && m.name != "<init>")
            };
            let using = match op {
                0xB7 if is_own() => Some(Use::Call),
                0xB2 => Some(Use::GetStatic),
                0xB3 => Some(Use::PutStatic),
                0xB4 => Some(Use::Get),
                0xB5 => Some(Use::Put),
                0xB6 | 0xB9 => Some(Use::Call),
                0xB8 => Some(Use::CallStatic),
                // Loads, `dup…`, returns
                0x15..=0x2D | 0x59..=0x5E | 0xAC..=0xB1 => None,
                _ => return None,
            };
            if let Some(using) = using {
                let member = self.member(u16_at(code, at + 1))?;
                if found.replace((member, using)).is_some() {
                    return None;
                }
            }
            at += instruction_length(code, at)?;
        }
        found
    }

    fn code<'a>(&self, method: &'a Method) -> Option<&'a [u8]> {
        let (_, code) =
            (method.attributes.iter()).find(|(name, _)| self.text(*name) == Some("Code"))?;
        let length = u32::from_be_bytes(code.get(4..8)?.try_into().ok()?) as usize;
        code.get(8..8 + length)
    }

    /// Replaces each use of a member that is in `private`. The value says what stands behind it, if it is an accessor.
    /// `link` is the class of [`link_source`]. Gives whether anything was replaced.
    pub fn use_private(
        &mut self,
        private: &HashMap<Member, Option<(Member, Use)>>,
        link: &str,
    ) -> anyhow::Result<bool> {
        let this = self
            .class_name(u16_at(&self.head, 2))
            .context("The class has no name")?
            .to_owned();
        let superclass = self.superclass().map(str::to_owned);
        let constructed: Vec<String> = (private.keys())
            .filter(|m| m.name == "<init>" && Some(&m.owner) != superclass.as_ref())
            .map(|m| m.owner.clone())
            .collect();
        let mut bridges: Vec<(Member, Use, String)> = Vec::new();
        for index in 0..self.methods.len() {
            let mut edits: Vec<(usize, [u8; 3])> = Vec::new();
            let mut calls = Vec::new();
            {
                let Some(code) = self.code(&self.methods[index]) else {
                    continue;
                };
                let mut at = 0;
                while at < code.len() {
                    let op = code[at];
                    let length = instruction_length(code, at).context("Unknown instruction")?;
                    if op == 0xBB && code.get(at + 3) == Some(&0x59) {
                        // `new` and `dup`: the bridge creates the object.
                        let class = self.class_name(u16_at(code, at + 1));
                        if class.is_some_and(|c| constructed.iter().any(|o| o == c)) {
                            edits.push((at, [0, 0, 0]));
                            edits.push((at + 1, [0, 0, 0]));
                        }
                    }
                    if (0xB2..=0xB9).contains(&op) {
                        let member = self
                            .member(u16_at(code, at + 1))
                            .context("Unknown member")?;
                        if op == 0xB7 && member.name == "<init>" {
                            if constructed.contains(&member.owner) {
                                calls.push((at, member, Use::New));
                            }
                        } else if let Some(behind) = private.get(&member) {
                            let using = match op {
                                0xB2 => Use::GetStatic,
                                0xB3 => Use::PutStatic,
                                0xB4 => Use::Get,
                                0xB5 => Use::Put,
                                0xB8 => Use::CallStatic,
                                _ => Use::Call,
                            };
                            let (member, using) = behind.clone().unwrap_or((member, using));
                            calls.push((at, member, using));
                        }
                    }
                    at += length;
                }
            }
            for (at, member, using) in calls {
                let bridge = match bridges
                    .iter()
                    .position(|(m, u, _)| *m == member && *u == using)
                {
                    Some(bridge) => bridge,
                    None => {
                        let descriptor = bridge_descriptor(&member, using);
                        bridges.push((member, using, descriptor));
                        bridges.len() - 1
                    }
                };
                let descriptor = bridges[bridge].2.clone();
                let method = self.add_member(&this, &format!("semadex${bridge}"), &descriptor);
                let [high, low] = method.to_be_bytes();
                edits.push((at, [0xB8, high, low]));
            }
            let name = self.methods[index]
                .attributes
                .iter()
                .position(|(n, _)| self.text(*n) == Some("Code"));
            if let Some(name) = name {
                let code = &mut self.methods[index].attributes[name].1;
                for (at, bytes) in edits {
                    let wide = code[8 + at] == 0xB9;
                    code[8 + at..8 + at + 3].copy_from_slice(&bytes);
                    if wide {
                        code[8 + at + 3..8 + at + 5].copy_from_slice(&[0, 0]);
                    }
                }
            }
        }
        if bridges.is_empty() {
            return Ok(false);
        }
        let link = self.add_member(link, "link", LINK_DESCRIPTOR);
        let handle = self.add(15, [&[6][..], &link.to_be_bytes()].concat());
        let code_name = self.add_text("Code");
        let mut bootstraps = Vec::new();
        for (index, (member, using, descriptor)) in bridges.iter().enumerate() {
            let owner = self.add_class(&member.owner);
            let kind = self.add(3, (*using as i32).to_be_bytes().to_vec());
            bootstraps.push([handle, 2, owner, kind].map(u16::to_be_bytes).concat());
            let name = if *using == Use::New {
                "create"
            } else {
                &member.name
            };
            let name_and_type = self.add_name_and_type(name, descriptor);
            let bootstrap = (self.bootstrap_count() + index) as u16;
            let dynamic = self.add(
                18,
                [bootstrap.to_be_bytes(), name_and_type.to_be_bytes()].concat(),
            );
            let (parameters, returned) =
                split_descriptor(descriptor).context("Unknown type of a member")?;
            let mut code = Vec::new();
            let mut slot = 0u8;
            for parameter in &parameters {
                let (load, size) = match parameter.as_bytes()[0] {
                    b'J' => (0x16, 2),
                    b'F' => (0x17, 1),
                    b'D' => (0x18, 2),
                    b'L' | b'[' => (0x19, 1),
                    _ => (0x15, 1),
                };
                code.extend([load, slot]);
                slot = slot.checked_add(size).context("Too many parameters")?;
            }
            code.push(0xBA);
            code.extend(dynamic.to_be_bytes());
            code.extend([0, 0]);
            code.push(match returned.as_bytes()[0] {
                b'V' => 0xB1,
                b'J' => 0xAD,
                b'F' => 0xAE,
                b'D' => 0xAF,
                b'L' | b'[' => 0xB0,
                _ => 0xAC,
            });
            let slots = u16::from(slot);
            let mut attribute = [slots.max(2), slots].map(u16::to_be_bytes).concat();
            attribute.extend((code.len() as u32).to_be_bytes());
            attribute.extend(code);
            attribute.extend([0; 4]);
            let method = Method {
                access: 0x1008, // static synthetic
                name: self.add_text(&format!("semadex${index}")),
                descriptor: self.add_text(descriptor),
                attributes: vec![(code_name, attribute)],
            };
            self.methods.push(method);
        }
        let bootstrap_name = self.add_text("BootstrapMethods");
        let at = self
            .attributes
            .iter()
            .position(|(name, _)| self.text(*name) == Some("BootstrapMethods"))
            .unwrap_or_else(|| {
                self.attributes.push((bootstrap_name, vec![0, 0]));
                self.attributes.len() - 1
            });
        let content = &mut self.attributes[at].1;
        let count = u16_at(content, 0) + bootstraps.len() as u16;
        content[..2].copy_from_slice(&count.to_be_bytes());
        content.extend(bootstraps.concat());
        Ok(true)
    }

    fn bootstrap_count(&self) -> usize {
        self.attributes
            .iter()
            .find(|(name, _)| self.text(*name) == Some("BootstrapMethods"))
            .map_or(0, |(_, content)| u16_at(content, 0) as usize)
    }

    fn add(&mut self, tag: u8, bytes: Vec<u8>) -> u16 {
        self.pool.push(Entry::Other(tag, bytes));
        self.pool.len() as u16 - 1
    }

    fn add_text(&mut self, text: &str) -> u16 {
        self.pool.push(Entry::Utf8(text.as_bytes().to_vec()));
        self.pool.len() as u16 - 1
    }

    fn add_class(&mut self, name: &str) -> u16 {
        let name = self.add_text(name);
        self.add(7, name.to_be_bytes().to_vec())
    }

    fn add_name_and_type(&mut self, name: &str, descriptor: &str) -> u16 {
        let parts = [self.add_text(name), self.add_text(descriptor)];
        self.add(12, parts.map(u16::to_be_bytes).concat())
    }

    fn add_member(&mut self, class: &str, name: &str, descriptor: &str) -> u16 {
        let parts = [
            self.add_class(class),
            self.add_name_and_type(name, descriptor),
        ];
        self.add(10, parts.map(u16::to_be_bytes).concat())
    }
}

fn attributes(r: &mut Reader) -> anyhow::Result<Vec<(u16, Vec<u8>)>> {
    let mut out = Vec::new();
    for _ in 0..r.u2()? {
        let name = r.u2()?;
        let length = r.u4()?;
        out.push((name, r.take(length)?.to_vec()));
    }
    Ok(out)
}

fn write_attributes(out: &mut Vec<u8>, attributes: &[(u16, Vec<u8>)]) {
    out.extend((attributes.len() as u16).to_be_bytes());
    for (name, content) in attributes {
        out.extend(name.to_be_bytes());
        out.extend((content.len() as u32).to_be_bytes());
        out.extend(content);
    }
}

/// What the instruction takes from the stack and leaves there, as the descriptor of a static method.
fn bridge_descriptor(member: &Member, using: Use) -> String {
    let owner = format!("L{};", member.owner);
    let ty = &member.descriptor;
    match using {
        Use::Get => format!("({owner}){ty}"),
        Use::Put => format!("({owner}{ty})V"),
        Use::GetStatic => format!("(){ty}"),
        Use::PutStatic => format!("({ty})V"),
        Use::Call => format!("({owner}{}", &ty[1..]),
        Use::CallStatic => ty.clone(),
        Use::New => format!("{}{owner}", ty.trim_end_matches('V')),
    }
}

fn split_descriptor(descriptor: &str) -> Option<(Vec<&str>, &str)> {
    let (mut rest, returned) = descriptor.strip_prefix('(')?.split_once(')')?;
    let mut parameters = Vec::new();
    while !rest.is_empty() {
        let dimensions = rest.len() - rest.trim_start_matches('[').len();
        let end = match rest.as_bytes().get(dimensions)? {
            b'L' => rest.find(';')? + 1,
            _ => dimensions + 1,
        };
        parameters.push(&rest[..end]);
        rest = &rest[end..];
    }
    Some((parameters, returned))
}

fn instruction_length(code: &[u8], at: usize) -> Option<usize> {
    let word = |at: usize| Some(i32::from_be_bytes(code.get(at..at + 4)?.try_into().ok()?) as i64);
    let padded = (at + 4) & !3;
    Some(match code[at] {
        0x10 | 0x12 | 0x15..=0x19 | 0x36..=0x3A | 0xA9 | 0xBC => 2,
        0x11
        | 0x13
        | 0x14
        | 0x84
        | 0x99..=0xA8
        | 0xB2..=0xB8
        | 0xBB
        | 0xBD
        | 0xC0
        | 0xC1
        | 0xC6
        | 0xC7 => 3,
        0xB9 | 0xBA | 0xC8 | 0xC9 => 5,
        0xC5 => 4,
        0xC4 => {
            if *code.get(at + 1)? == 0x84 {
                6
            } else {
                4
            }
        }
        // `tableswitch` and `lookupswitch`
        0xAA => {
            let count = word(padded + 8)? - word(padded + 4)? + 1;
            padded + 12 + usize::try_from(count).ok()? * 4 - at
        }
        0xAB => padded + 8 + usize::try_from(word(padded + 4)?).ok()? * 8 - at,
        0x00..=0xC3 => 1,
        _ => return None,
    })
}
