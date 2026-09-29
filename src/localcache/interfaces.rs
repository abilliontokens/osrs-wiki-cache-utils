//! Interface components (JS5 index 3) in both the legacy if1 and the current
//! if3 layouts, rendered the way the Kotlin tool's `describeComponent` does:
//! defaults skipped, sizes and positions always with their modes, and packed
//! component references resolved to `interface:component` names.

use std::collections::HashMap;

use anyhow::Result;

use super::js5::Reader;

/// A hook argument: script ids and most arguments are ints, a few strings.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum HookArg {
    Int(i32),
    Text(String),
}

/// Hook names in decode order.
const HOOKS: [&str; 18] = [
    "onload",
    "onmouseover",
    "onmouseleave",
    "ontargetleave",
    "ontargetenter",
    "onvartransmit",
    "oninvtransmit",
    "onstattransmit",
    "ontimer",
    "onop",
    "onmouserepeat",
    "onclick",
    "onclickrepeat",
    "onrelease",
    "onhold",
    "ondrag",
    "ondragcomplete",
    "onscrollwheel",
];

/// Render order: the Kotlin tool's thirteen hooks first, then the rest.
const HOOK_ORDER: [usize; 18] = [0, 5, 6, 7, 8, 9, 11, 13, 1, 2, 15, 16, 17, 3, 4, 10, 12, 14];

/// One decoded component with the fields the rendering needs.
#[derive(Debug, Default)]
pub(crate) struct Component {
    pub kind: u8,
    pub layer: Option<u32>,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub width_mode: i8,
    pub height_mode: i8,
    pub x_mode: i8,
    pub y_mode: i8,
    pub hide: bool,
    pub no_click_through: bool,
    pub fill: bool,
    pub tiling: bool,
    pub colour: i32,
    pub trans: u8,
    pub graphic: i32,
    pub model: i32,
    pub text: String,
    pub font: i32,
    pub scroll_width: u16,
    pub scroll_height: u16,
    pub events: i32,
    pub ops: Vec<String>,
    pub hooks: Vec<Option<Vec<HookArg>>>,
    pub var_transmit: Vec<i32>,
    pub inv_transmit: Vec<i32>,
    pub stat_transmit: Vec<i32>,
}

/// Decodes one component; `packed` is `interface << 16 | component`, whose
/// high half completes the parent (layer) reference.
pub(crate) fn decode(packed: u32, data: &[u8]) -> Result<Component> {
    let mut reader = Reader::new(data);
    let mut component = Component {
        graphic: -1,
        model: -1,
        font: -1,
        ..Component::default()
    };
    if reader.peek()? == 0xFF {
        decode_if3(&mut component, &mut reader, packed)?;
    } else {
        decode_if1(&mut component, &mut reader, packed)?;
    }
    Ok(component)
}

fn layer(reader: &mut Reader<'_>, packed: u32) -> Result<Option<u32>> {
    Ok(match reader.u16()? {
        0xFFFF => None,
        parent => Some(u32::from(parent) | (packed & !0xFFFF)),
    })
}

fn flag(reader: &mut Reader<'_>) -> Result<bool> {
    Ok(reader.u8()? == 1)
}

fn decode_if3(component: &mut Component, reader: &mut Reader<'_>, packed: u32) -> Result<()> {
    reader.u8()?;
    component.kind = reader.u8()?;
    reader.u16()?; // content type
    component.x = i32::from(reader.i16()?);
    component.y = i32::from(reader.i16()?);
    component.width = i32::from(reader.u16()?);
    component.height = if component.kind == 9 {
        i32::from(reader.i16()?)
    } else {
        i32::from(reader.u16()?)
    };
    component.width_mode = reader.i8()?;
    component.height_mode = reader.i8()?;
    component.x_mode = reader.i8()?;
    component.y_mode = reader.i8()?;
    component.layer = layer(reader, packed)?;
    component.hide = flag(reader)?;
    match component.kind {
        0 => {
            component.scroll_width = reader.u16()?;
            component.scroll_height = reader.u16()?;
            component.no_click_through = flag(reader)?;
        }
        5 => {
            component.graphic = reader.i32()?;
            reader.u16()?; // texture
            component.tiling = flag(reader)?;
            component.trans = reader.u8()?;
            reader.u8()?; // outline
            reader.i32()?; // shadow colour
            reader.u8()?; // vertical flip
            reader.u8()?; // horizontal flip
        }
        6 => {
            component.model = reader.i32()?;
            for _ in 0..5 {
                reader.u16()?; // offsets x/y, rotations x/z/y
            }
            reader.u16()?; // zoom
            reader.u16()?; // animation
            reader.u8()?; // orthographic
            reader.u16()?;
            if component.width_mode != 0 {
                reader.u16()?;
            }
            if component.height_mode != 0 {
                reader.u16()?;
            }
        }
        4 => {
            component.font = reader.u16_or_none()?;
            component.text = reader.string()?;
            reader.u8()?; // line height
            reader.u8()?; // horizontal alignment
            reader.u8()?; // vertical alignment
            reader.u8()?; // shadow
            component.colour = reader.i32()?;
        }
        3 => {
            component.colour = reader.i32()?;
            component.fill = flag(reader)?;
            component.trans = reader.u8()?;
        }
        9 => {
            reader.u8()?; // line width
            component.colour = reader.i32()?;
            reader.u8()?; // line direction
        }
        _ => {}
    }
    component.events = reader.u24()? as i32;
    reader.string()?; // op base
    let ops = reader.u8()?;
    component.ops = (0..ops).map(|_| reader.string()).collect::<Result<_>>()?;
    reader.u8()?; // drag dead zone
    reader.u8()?; // drag dead time
    reader.u8()?; // drag render behaviour
    reader.string()?; // target verb
    component.hooks = (0..HOOKS.len())
        .map(|_| hook(reader))
        .collect::<Result<_>>()?;
    component.var_transmit = triggers(reader)?;
    component.inv_transmit = triggers(reader)?;
    component.stat_transmit = triggers(reader)?;
    Ok(())
}

fn hook(reader: &mut Reader<'_>) -> Result<Option<Vec<HookArg>>> {
    let count = reader.u8()?;
    if count == 0 {
        return Ok(None);
    }
    (0..count)
        .map(|_| {
            Ok(if reader.u8()? == 0 {
                HookArg::Int(reader.i32()?)
            } else {
                HookArg::Text(reader.string()?)
            })
        })
        .collect::<Result<Vec<_>>>()
        .map(Some)
}

fn triggers(reader: &mut Reader<'_>) -> Result<Vec<i32>> {
    let count = reader.u8()?;
    (0..count).map(|_| reader.i32()).collect()
}

fn decode_if1(component: &mut Component, reader: &mut Reader<'_>, packed: u32) -> Result<()> {
    component.kind = reader.u8()?;
    let menu = reader.u8()?;
    reader.u16()?; // content type
    component.x = i32::from(reader.i16()?);
    component.y = i32::from(reader.i16()?);
    component.width = i32::from(reader.u16()?);
    component.height = i32::from(reader.u16()?);
    component.trans = reader.u8()?;
    component.layer = layer(reader, packed)?;
    reader.u16()?; // hovered sibling
    let comparisons = reader.u8()?;
    for _ in 0..comparisons {
        reader.u8()?;
        reader.u16()?;
    }
    let scripts = reader.u8()?;
    for _ in 0..scripts {
        let length = reader.u16()?;
        for _ in 0..length {
            reader.u16()?;
        }
    }
    let kind = component.kind;
    let mut events = 0i32;
    if kind == 0 {
        component.scroll_height = reader.u16()?;
        component.hide = flag(reader)?;
    }
    if kind == 1 {
        reader.u16()?;
        reader.u8()?;
    }
    if kind == 2 {
        for bit in [0x1000_0000u32, 0x4000_0000, 0x8000_0000, 0x2000_0000] {
            if flag(reader)? {
                events |= bit as i32;
            }
        }
        reader.u8()?; // x pitch
        reader.u8()?; // y pitch
        for _ in 0..20 {
            if flag(reader)? {
                reader.i16()?;
                reader.i16()?;
                reader.i32()?;
            }
        }
        component.ops = if1_ops(reader, &mut events)?;
    }
    if kind == 3 {
        component.fill = flag(reader)?;
    }
    if kind == 4 || kind == 1 {
        reader.u8()?; // horizontal alignment
        reader.u8()?; // vertical alignment
        reader.u8()?; // line height
        component.font = reader.u16_or_none()?;
        reader.u8()?; // shadow
    }
    if kind == 4 {
        component.text = reader.string()?;
        reader.string()?; // alternate text
    }
    if matches!(kind, 1 | 3 | 4) {
        component.colour = reader.i32()?;
    }
    if matches!(kind, 3 | 4) {
        reader.i32()?; // alternate colour
        reader.i32()?; // hovered colour
        reader.i32()?; // alternate hovered colour
    }
    if kind == 5 {
        component.graphic = reader.i32()?;
        reader.i32()?; // alternate graphic
    }
    if kind == 6 {
        component.model = reader.i32()?;
        reader.i32()?; // alternate model
        reader.u16()?; // animation
        reader.u16()?; // alternate animation
        reader.u16()?; // zoom
        reader.u16()?; // rotation x
        reader.u16()?; // rotation z
    }
    if kind == 7 {
        reader.u8()?; // horizontal alignment
        component.font = reader.u16_or_none()?;
        reader.u8()?; // shadow
        component.colour = reader.i32()?;
        reader.i16()?; // x pitch
        reader.i16()?; // y pitch
        if flag(reader)? {
            events |= 0x4000_0000;
        }
        component.ops = if1_ops(reader, &mut events)?;
    }
    if kind == 8 {
        component.text = reader.string()?;
    }
    if menu == 2 || kind == 2 {
        reader.string()?; // target verb
        reader.string()?; // spell name
        events |= i32::from(reader.u16()? & 63) << 11;
    }
    if matches!(menu, 1 | 4 | 5 | 6) {
        reader.string()?; // tooltip
    }
    if matches!(menu, 1 | 4 | 5) {
        events |= 0x40_0000;
    }
    if menu == 6 {
        events |= 1;
    }
    component.events = events;
    Ok(())
}

/// Five legacy option strings; each non-empty one enables its op bit.
fn if1_ops(reader: &mut Reader<'_>, events: &mut i32) -> Result<Vec<String>> {
    let mut ops = Vec::with_capacity(5);
    for index in 0..5 {
        let text = reader.string()?;
        if !text.is_empty() {
            *events |= 1 << (index + 23);
        }
        ops.push(text);
    }
    Ok(ops)
}

/// Interface and component names, from gamevals or `interface_<id>`/`com_<n>`.
pub(crate) struct Names<'a> {
    pub interfaces: &'a HashMap<u32, InterfaceNames>,
}

/// One interface's gameval name, component names, and component count.
#[derive(Debug, Default)]
pub(crate) struct InterfaceNames {
    pub name: Option<String>,
    pub components: HashMap<u32, String>,
    pub component_ids: std::collections::HashSet<u32>,
}

impl Names<'_> {
    pub fn interface(&self, id: u32) -> String {
        self.interfaces
            .get(&id)
            .and_then(|names| names.name.clone())
            .unwrap_or_else(|| format!("interface_{id}"))
    }

    pub fn component(&self, interface: u32, component: u32) -> String {
        self.interfaces
            .get(&interface)
            .and_then(|names| names.components.get(&component).cloned())
            .unwrap_or_else(|| format!("com_{component}"))
    }

    /// `interface:component` for a packed reference, `interface:<n>` when the
    /// component does not exist, or the bare number when the interface does not.
    pub fn resolve(&self, packed: u32) -> String {
        let interface = packed >> 16;
        let component = packed & 0xFFFF;
        let Some(names) = self.interfaces.get(&interface) else {
            return packed.to_string();
        };
        let interface_name = self.interface(interface);
        if names.component_ids.contains(&component) {
            format!("{interface_name}:{}", self.component(interface, component))
        } else {
            format!("{interface_name}:{component}")
        }
    }
}

pub(crate) fn type_name(kind: u8) -> String {
    match kind {
        0 => "layer".to_string(),
        1 => "unused".to_string(),
        2 => "inventory".to_string(),
        3 => "rectangle".to_string(),
        4 => "text".to_string(),
        5 => "graphic".to_string(),
        6 => "model".to_string(),
        7 => "inventory_text".to_string(),
        8 => "tooltip".to_string(),
        9 => "line".to_string(),
        other => format!("type_{other}"),
    }
}

/// `abs`, `minus`, or `proportion` (16384 = the whole parent).
fn size_mode(mode: i8) -> String {
    match mode {
        0 => "abs".to_string(),
        1 => "minus".to_string(),
        2 => "proportion".to_string(),
        other => format!("mode_{other}"),
    }
}

fn position_mode(mode: i8, horizontal: bool) -> String {
    match (mode, horizontal) {
        (0, true) => "abs_left".to_string(),
        (0, false) => "abs_top".to_string(),
        (1, _) => "abs_centre".to_string(),
        (2, true) => "abs_right".to_string(),
        (2, false) => "abs_bottom".to_string(),
        (3, true) => "align_left".to_string(),
        (3, false) => "align_top".to_string(),
        (4, _) => "align_centre".to_string(),
        (5, true) => "align_right".to_string(),
        (5, false) => "align_bottom".to_string(),
        (other, _) => format!("mode_{other}"),
    }
}

/// `key=value; ...` in the Kotlin tool's field order, skipping defaults.
pub(crate) fn describe(component: &Component, names: &Names<'_>) -> String {
    let mut props: Vec<(String, String)> = vec![("type".to_string(), type_name(component.kind))];
    if let Some(layer) = component.layer {
        props.push(("layer".to_string(), names.resolve(layer)));
    }
    props.push((
        "pos".to_string(),
        format!(
            "{},{} ({},{})",
            component.x,
            component.y,
            position_mode(component.x_mode, true),
            position_mode(component.y_mode, false)
        ),
    ));
    props.push((
        "size".to_string(),
        format!(
            "{},{} ({},{})",
            component.width,
            component.height,
            size_mode(component.width_mode),
            size_mode(component.height_mode)
        ),
    ));
    for (enabled, key) in [
        (component.hide, "hide"),
        (component.no_click_through, "noclickthrough"),
        (component.fill, "fill"),
        (component.tiling, "tiling"),
    ] {
        if enabled {
            props.push((key.to_string(), "yes".to_string()));
        }
    }
    if component.colour != 0 {
        props.push((
            "colour".to_string(),
            format!("0x{:06x}", component.colour & 0xFF_FFFF),
        ));
    }
    if component.trans != 0 {
        props.push(("trans".to_string(), component.trans.to_string()));
    }
    if component.graphic != -1 {
        props.push(("graphic".to_string(), component.graphic.to_string()));
    }
    if component.model != -1 {
        props.push(("model".to_string(), component.model.to_string()));
    }
    if !component.text.trim().is_empty() {
        props.push(("text".to_string(), component.text.clone()));
    }
    if component.font != -1 {
        props.push(("textfont".to_string(), component.font.to_string()));
    }
    if component.scroll_height != 0 {
        props.push((
            "scrollheight".to_string(),
            component.scroll_height.to_string(),
        ));
    }
    if component.scroll_width != 0 {
        props.push((
            "scrollwidth".to_string(),
            component.scroll_width.to_string(),
        ));
    }
    if component.events != 0 {
        props.push(("events".to_string(), format!("0x{:x}", component.events)));
    }
    for (index, op) in component.ops.iter().enumerate() {
        if !op.trim().is_empty() {
            props.push((format!("op{}", index + 1), op.clone()));
        }
    }
    for index in HOOK_ORDER {
        if let Some(Some(hook)) = component.hooks.get(index)
            && let Some((script, args)) = hook.split_first()
        {
            let args = args
                .iter()
                .map(|arg| hook_arg(arg, names))
                .collect::<Vec<_>>()
                .join(", ");
            props.push((
                HOOKS[index].to_string(),
                format!("script{}({args})", scalar(script)),
            ));
        }
    }
    for (key, prefix, values) in [
        ("vartransmitlist", "var", &component.var_transmit),
        ("invtransmitlist", "inv", &component.inv_transmit),
        ("stattransmitlist", "stat", &component.stat_transmit),
    ] {
        if !values.is_empty() {
            let rendered = values
                .iter()
                .map(|value| format!("{prefix}{value}"))
                .collect::<Vec<_>>()
                .join(",");
            props.push((key.to_string(), rendered));
        }
    }
    props
        .into_iter()
        .map(|(key, value)| format!("{key}={value}"))
        .collect::<Vec<_>>()
        .join("; ")
}

fn scalar(arg: &HookArg) -> String {
    match arg {
        HookArg::Int(value) => value.to_string(),
        HookArg::Text(text) => text.clone(),
    }
}

/// Ints above `0xFFFF` that name a component render `<n>-><interface:component>`.
fn hook_arg(arg: &HookArg, names: &Names<'_>) -> String {
    if let HookArg::Int(value) = arg
        && *value > 0xFFFF
    {
        let resolved = names.resolve(*value as u32);
        if resolved != value.to_string() {
            return format!("{value}->{resolved}");
        }
    }
    scalar(arg)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names() -> HashMap<u32, InterfaceNames> {
        let mut interfaces = HashMap::new();
        interfaces.insert(
            5,
            InterfaceNames {
                name: Some("bank".to_string()),
                components: HashMap::from([(1, "frame".to_string())]),
                component_ids: [0, 1, 2].into_iter().collect(),
            },
        );
        interfaces
    }

    fn if3_text_component() -> Vec<u8> {
        let mut data = vec![0xFF, 4, 0, 0, 0, 10, 0xFF, 0xFE, 0, 100, 0, 20, 1, 0, 3, 0];
        data.extend([0, 1, 0]); // layer 1, not hidden
        data.extend([0, 7]); // font 7
        data.extend(b"Deposit\0");
        data.extend([0, 1, 1, 1, 0, 0xFF, 0x98, 0x1F]); // line height, aligns, shadow, colour
        data.extend([0, 0, 0x7E]); // events
        data.extend(b"\0"); // op base
        data.extend([1]);
        data.extend(b"Toggle\0");
        data.extend([0, 0, 0]);
        data.extend(b"\0"); // target verb
        data.push(2); // onload: script 42, packed (5 << 16 | 1)
        data.extend([0, 0, 0, 0, 42, 0, 0, 5, 0, 1]);
        data.extend([0; 17]); // remaining hooks
        data.extend([1, 0, 0, 1, 0x2C, 0, 0]); // var transmit 300, no inv/stat lists
        data
    }

    #[test]
    fn if3_components_render_like_the_kotlin_tool() {
        let interfaces = names();
        let names = Names {
            interfaces: &interfaces,
        };
        let component = decode(5 << 16 | 2, &if3_text_component()).unwrap();
        assert_eq!(
            describe(&component, &names),
            "type=text; layer=bank:frame; pos=10,-2 (align_left,abs_top); size=100,20 (minus,abs); \
             colour=0xff981f; text=Deposit; textfont=7; events=0x7e; op1=Toggle; \
             onload=script42(327681->bank:frame); vartransmitlist=var300"
        );
    }

    #[test]
    fn packed_references_fall_back_to_ids_and_numbers() {
        let interfaces = names();
        let names = Names {
            interfaces: &interfaces,
        };
        assert_eq!(names.resolve(5 << 16 | 2), "bank:com_2");
        assert_eq!(names.resolve(5 << 16 | 9), "bank:9");
        assert_eq!(names.resolve(6 << 16 | 1), (6u32 << 16 | 1).to_string());
    }

    #[test]
    fn if1_inventory_ops_set_their_event_bits() {
        let mut data = vec![
            2, 0, 0, 0, 0, 0, 0, 0, 0, 4, 0, 7, 0, 0xFF, 0xFF, 0xFF, 0xFF, 0, 0,
        ];
        data.extend([1, 0, 0, 0, 0, 0]); // one flag, pitches
        data.extend([0; 20]); // no sprites
        data.extend(b"Eat\0\0\0\0\0");
        data.extend(b"\0\0"); // target verb, spell name
        data.extend([0, 0]);
        let component = decode(0, &data).unwrap();
        assert_eq!(component.ops[0], "Eat");
        assert_eq!(component.events, 0x1000_0000 | 1 << 23);
    }
}
