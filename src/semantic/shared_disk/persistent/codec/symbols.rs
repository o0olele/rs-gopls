use std::collections::HashSet;
use std::num::NonZeroU32;
use std::sync::Arc;

use crate::symbols::{
    ConstraintTerm, Container, DiagnosticDeclaration, DiagnosticOutline, FileSymbols,
    FunctionOrigin, FunctionSignature, GenericParameter, InlineField, InlineType, NamedType,
    OutlineKind, Symbol, SymbolKind, TypeConstraint, TypeDetails, TypeRef, TypeRefKind,
    WorkspaceSymbolDeclaration, WorkspaceSymbolName, WorkspaceSymbolProjection,
};

use super::wire::{Reader, Wire, Writer, wire_fields};

wire_fields!(TypeRef, { pointers, kind });
wire_fields!(NamedType, { qualifier, name, arguments });
wire_fields!(InlineField, { name, embedded, tag, ty });
wire_fields!(Symbol, { range, kind, pointer_receiver, receiver_parameters, addressable });
wire_fields!(GenericParameter, { name, name_range, constraint });
wire_fields!(TypeConstraint, { methods, approximation, terms });
wire_fields!(ConstraintTerm, { reference, approximate });
wire_fields!(TypeDetails, { alias, underlying, interface, structure, method_names, embedded, parameters, has_type_terms });
wire_fields!(FileSymbols, { declarations, members, types });
wire_fields!(DiagnosticOutline, { package, declarations });
wire_fields!(DiagnosticDeclaration, { name, kind, receiver, selection_range, direct_fields });
wire_fields!(WorkspaceSymbolDeclaration, { name, owner, kind, range });

// Shared signatures and inline types use postorder ids. A malformed reference
// can only name an already decoded object, so it cannot introduce a cycle.
macro_rules! shared_wire {
    ($type:ty, $ids:ident, $values:ident, { $($field:ident),+ $(,)? }) => {
        impl Wire for $type {
            fn write<'a>(&'a self, out: &mut Writer<'a>) -> Option<()> {
                $(out.item(&self.$field)?;)+
                Some(())
            }

            fn read(input: &mut Reader<'_>) -> Option<Self> {
                Some(Self { $($field: input.item()?,)+ })
            }

            fn write_arc<'a>(value: &'a Arc<Self>, out: &mut Writer<'a>) -> Option<()> {
                let pointer = Arc::as_ptr(value);
                if let Some(&id) = out.$ids.get(&pointer) {
                    return out.number(id);
                }
                out.number(0)?;
                out.item(value.as_ref())?;
                out.$ids.insert(pointer, out.$ids.len() + 1);
                Some(())
            }

            fn read_arc(input: &mut Reader<'_>) -> Option<Arc<Self>> {
                let id = input.number()?;
                if id != 0 {
                    let (value, height) = input.$values.get(id - 1)?.clone();
                    return input.reuse(value, height);
                }
                let (value, height) = input.shared::<Self>()?;
                input.$values.push((value.clone(), height));
                Some(value)
            }
        }
    }
}

shared_wire!(InlineType, inline_ids, inline_types, { origin, interface, members, embedded, fields, has_type_terms });
shared_wire!(FunctionSignature, signature_ids, signatures, { origin, result_tuple, results, parameters, parameters_known, variadic, type_parameters });

impl Wire for TypeRefKind {
    fn write<'a>(&'a self, out: &mut Writer<'a>) -> Option<()> {
        match self {
            Self::Named(value) => {
                out.tag(0)?;
                out.item(value)
            }
            Self::Container(value, range) => {
                out.tag(1)?;
                out.item(value.as_ref())?;
                out.item(range)
            }
            Self::Inline(value) => {
                out.tag(2)?;
                out.item(value)
            }
            Self::Function(value) => {
                out.tag(3)?;
                out.item(value)
            }
        }
    }

    fn read(input: &mut Reader<'_>) -> Option<Self> {
        match input.tag()? {
            0 => Some(Self::Named(input.item()?)),
            1 => {
                input.account(size_of::<Container<TypeRef>>())?;
                Some(Self::Container(Box::new(input.item()?), input.item()?))
            }
            2 => Some(Self::Inline(input.item()?)),
            3 => Some(Self::Function(input.item()?)),
            _ => None,
        }
    }
}

impl Wire for Container<TypeRef> {
    fn write<'a>(&'a self, out: &mut Writer<'a>) -> Option<()> {
        match self {
            Self::Slice(element) => {
                out.tag(0)?;
                out.item(element)
            }
            Self::Array { element, length } => {
                out.tag(1)?;
                out.item(element)?;
                out.item(length)
            }
            Self::Map { key, value } => {
                out.tag(2)?;
                out.item(key)?;
                out.item(value)
            }
            Self::Channel {
                element,
                receive,
                send,
            } => {
                out.tag(3)?;
                out.item(element)?;
                out.item(receive)?;
                out.item(send)
            }
        }
    }

    fn read(input: &mut Reader<'_>) -> Option<Self> {
        match input.tag()? {
            0 => Some(Self::Slice(input.item()?)),
            1 => Some(Self::Array {
                element: input.item()?,
                length: input.item()?,
            }),
            2 => Some(Self::Map {
                key: input.item()?,
                value: input.item()?,
            }),
            3 => Some(Self::Channel {
                element: input.item()?,
                receive: input.item()?,
                send: input.item()?,
            }),
            _ => None,
        }
    }
}

impl Wire for SymbolKind {
    fn write<'a>(&'a self, out: &mut Writer<'a>) -> Option<()> {
        match self {
            Self::Value(value) => {
                out.tag(0)?;
                out.item(value)
            }
            Self::InferredValue {
                initializer,
                result_index,
            } => {
                out.tag(1)?;
                out.item(initializer)?;
                out.item(result_index)
            }
            Self::Type => out.tag(2),
            Self::Function(signature) => {
                out.tag(3)?;
                out.item(signature)
            }
        }
    }

    fn read(input: &mut Reader<'_>) -> Option<Self> {
        match input.tag()? {
            0 => Some(Self::Value(input.item()?)),
            1 => Some(Self::InferredValue {
                initializer: input.item()?,
                result_index: input.item()?,
            }),
            2 => Some(Self::Type),
            3 => Some(Self::Function(input.item()?)),
            _ => None,
        }
    }
}

impl Wire for FunctionOrigin {
    fn write<'a>(&'a self, out: &mut Writer<'a>) -> Option<()> {
        match self {
            Self::Name(range) => {
                out.tag(0)?;
                out.item(range)
            }
            Self::FuncKeyword(range) => {
                out.tag(1)?;
                out.item(range)
            }
        }
    }

    fn read(input: &mut Reader<'_>) -> Option<Self> {
        match input.tag()? {
            0 => Some(Self::Name(input.item()?)),
            1 => Some(Self::FuncKeyword(input.item()?)),
            _ => None,
        }
    }
}

impl Wire for OutlineKind {
    fn write<'a>(&'a self, out: &mut Writer<'a>) -> Option<()> {
        out.tag(match self {
            Self::Constant => 0,
            Self::Variable => 1,
            Self::Class => 2,
            Self::Struct => 3,
            Self::Interface => 4,
            Self::EmbeddedInterface => 5,
            Self::Field => 6,
            Self::Function => 7,
            Self::Method => 8,
        })
    }

    fn read(input: &mut Reader<'_>) -> Option<Self> {
        match input.tag()? {
            0 => Some(Self::Constant),
            1 => Some(Self::Variable),
            2 => Some(Self::Class),
            3 => Some(Self::Struct),
            4 => Some(Self::Interface),
            5 => Some(Self::EmbeddedInterface),
            6 => Some(Self::Field),
            7 => Some(Self::Function),
            8 => Some(Self::Method),
            _ => None,
        }
    }
}

impl Wire for WorkspaceSymbolName {
    fn write<'a>(&'a self, out: &mut Writer<'a>) -> Option<()> {
        out.number(self.0.get() as usize)
    }

    fn read(input: &mut Reader<'_>) -> Option<Self> {
        Some(Self(NonZeroU32::new(input.item()?)?))
    }
}

impl Wire for WorkspaceSymbolProjection {
    fn write<'a>(&'a self, out: &mut Writer<'a>) -> Option<()> {
        out.count(self.string_offsets.len().checked_sub(1)?)?;
        for offsets in self.string_offsets.windows(2) {
            out.string(self.strings.get(offsets[0] as usize..offsets[1] as usize)?)?;
        }
        out.item(&self.package)?;
        out.item(&self.entries)
    }

    fn read(input: &mut Reader<'_>) -> Option<Self> {
        let count = input.count(size_of::<u32>() + 3 * size_of::<&str>())?;
        let mut unique = HashSet::with_capacity(count);
        let mut strings = String::new();
        let mut offsets = Vec::with_capacity(count + 1);
        offsets.push(0);
        for _ in 0..count {
            let string = input.interned()?;
            if !unique.insert(string) {
                return None;
            }
            strings.push_str(string);
            offsets.push(u32::try_from(strings.len()).ok()?);
        }
        let package: Option<WorkspaceSymbolName> = input.item()?;
        let entries: Box<[WorkspaceSymbolDeclaration]> = input.item()?;
        if package.is_some_and(|name| name.index() >= count)
            || entries.iter().any(|entry| {
                entry.name.index() >= count || entry.owner.is_some_and(|name| name.index() >= count)
            })
        {
            return None;
        }
        Some(Self {
            package,
            strings: strings.into_boxed_str(),
            string_offsets: offsets.into_boxed_slice(),
            entries,
        })
    }
}
