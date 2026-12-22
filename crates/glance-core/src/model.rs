use compact_str::CompactString;
use serde::{Deserialize, Serialize};
use std::fmt;

pub const NO_NODE: u32 = u32::MAX;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    #[inline]
    pub const fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self { x, y, w, h }
    }

    #[inline]
    pub const fn from_ltrb(left: i32, top: i32, right: i32, bottom: i32) -> Self {
        let w = right.saturating_sub(left);
        let h = bottom.saturating_sub(top);
        Self {
            x: left,
            y: top,
            w: if w < 0 { 0 } else { w },
            h: if h < 0 { 0 } else { h },
        }
    }

    #[inline]
    pub const fn right(self) -> i32 {
        self.x.saturating_add(self.w)
    }

    #[inline]
    pub const fn bottom(self) -> i32 {
        self.y.saturating_add(self.h)
    }

    #[inline]
    pub const fn is_empty(self) -> bool {
        self.w <= 0 || self.h <= 0
    }

    #[inline]
    pub const fn area(self) -> i64 {
        if self.is_empty() {
            0
        } else {
            (self.w as i64) * (self.h as i64)
        }
    }

    #[inline]
    pub const fn center(self) -> (i32, i32) {
        (self.x + self.w / 2, self.y + self.h / 2)
    }

    #[inline]
    pub const fn contains_point(self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.right() && py >= self.y && py < self.bottom()
    }

    #[inline]
    pub const fn intersects(self, other: Rect) -> bool {
        !self.is_empty()
            && !other.is_empty()
            && self.x < other.right()
            && self.right() > other.x
            && self.y < other.bottom()
            && self.bottom() > other.y
    }

    #[inline]
    pub fn intersection(self, other: Rect) -> Rect {
        let l = self.x.max(other.x);
        let t = self.y.max(other.y);
        let r = self.right().min(other.right());
        let b = self.bottom().min(other.bottom());
        Rect::from_ltrb(l, t, r, b)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum NodeSource {
    Uia,
    Ocr,
}

/// Stable short node identifier: `e1`, `e2`... for UIA and `o1`, `o2`... for OCR.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct NodeId {
    pub source: NodeSource,
    pub num: u32,
}

impl NodeId {
    #[inline]
    pub const fn uia(num: u32) -> Self {
        Self {
            source: NodeSource::Uia,
            num,
        }
    }

    #[inline]
    pub const fn ocr(num: u32) -> Self {
        Self {
            source: NodeSource::Ocr,
            num,
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        let s = s.trim();
        let (prefix, rest) = s.split_at_checked(1)?;
        let num = rest.parse::<u32>().ok()?;
        match prefix {
            "e" | "E" => Some(Self::uia(num)),
            "o" | "O" => Some(Self::ocr(num)),
            _ => None,
        }
    }

    #[inline]
    pub fn write_to(&self, out: &mut String) {
        out.push(match self.source {
            NodeSource::Uia => 'e',
            NodeSource::Ocr => 'o',
        });
        let mut buf = itoa::Buffer::new();
        out.push_str(buf.format(self.num));
    }
}

impl fmt::Display for NodeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.source {
            NodeSource::Uia => write!(f, "e{}", self.num),
            NodeSource::Ocr => write!(f, "o{}", self.num),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(u8)]
pub enum ControlRole {
    Window,
    Pane,
    Group,
    Custom,
    Button,
    SplitButton,
    Edit,
    Document,
    Text,
    CheckBox,
    RadioButton,
    ComboBox,
    List,
    ListItem,
    Menu,
    MenuBar,
    MenuItem,
    Tab,
    TabItem,
    Tree,
    TreeItem,
    Hyperlink,
    Image,
    ScrollBar,
    Slider,
    Spinner,
    Table,
    DataGrid,
    DataItem,
    Header,
    HeaderItem,
    ToolBar,
    StatusBar,
    TitleBar,
    ProgressBar,
    Calendar,
    AppBar,
    ToolTip,
    Separator,
    Thumb,
    Unknown,
}

impl ControlRole {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Window => "Window",
            Self::Pane => "Pane",
            Self::Group => "Group",
            Self::Custom => "Custom",
            Self::Button => "Button",
            Self::SplitButton => "SplitButton",
            Self::Edit => "Edit",
            Self::Document => "Document",
            Self::Text => "Text",
            Self::CheckBox => "CheckBox",
            Self::RadioButton => "RadioButton",
            Self::ComboBox => "ComboBox",
            Self::List => "List",
            Self::ListItem => "ListItem",
            Self::Menu => "Menu",
            Self::MenuBar => "MenuBar",
            Self::MenuItem => "MenuItem",
            Self::Tab => "Tab",
            Self::TabItem => "TabItem",
            Self::Tree => "Tree",
            Self::TreeItem => "TreeItem",
            Self::Hyperlink => "Hyperlink",
            Self::Image => "Image",
            Self::ScrollBar => "ScrollBar",
            Self::Slider => "Slider",
            Self::Spinner => "Spinner",
            Self::Table => "Table",
            Self::DataGrid => "DataGrid",
            Self::DataItem => "DataItem",
            Self::Header => "Header",
            Self::HeaderItem => "HeaderItem",
            Self::ToolBar => "ToolBar",
            Self::StatusBar => "StatusBar",
            Self::TitleBar => "TitleBar",
            Self::ProgressBar => "ProgressBar",
            Self::Calendar => "Calendar",
            Self::AppBar => "AppBar",
            Self::ToolTip => "ToolTip",
            Self::Separator => "Separator",
            Self::Thumb => "Thumb",
            Self::Unknown => "Unknown",
        }
    }

    /// Maps Windows UIA_CONTROLTYPE_ID (50000..50040) to ControlRole.
    pub const fn from_uia_id(id: i32) -> Self {
        match id {
            50000 => Self::Button,
            50001 => Self::Calendar,
            50002 => Self::CheckBox,
            50003 => Self::ComboBox,
            50004 => Self::Edit,
            50005 => Self::Hyperlink,
            50006 => Self::Image,
            50007 => Self::ListItem,
            50008 => Self::List,
            50009 => Self::Menu,
            50010 => Self::MenuBar,
            50011 => Self::MenuItem,
            50012 => Self::ProgressBar,
            50013 => Self::RadioButton,
            50014 => Self::ScrollBar,
            50015 => Self::Slider,
            50016 => Self::Spinner,
            50017 => Self::StatusBar,
            50018 => Self::Tab,
            50019 => Self::TabItem,
            50020 => Self::Text,
            50021 => Self::ToolBar,
            50022 => Self::ToolTip,
            50023 => Self::Tree,
            50024 => Self::TreeItem,
            50025 => Self::Custom,
            50026 => Self::Group,
            50027 => Self::Thumb,
            50028 => Self::DataGrid,
            50029 => Self::DataItem,
            50030 => Self::Document,
            50031 => Self::SplitButton,
            50032 => Self::Window,
            50033 => Self::Pane,
            50034 => Self::Header,
            50035 => Self::HeaderItem,
            50036 => Self::Table,
            50037 => Self::TitleBar,
            50038 => Self::Separator,
            50040 => Self::AppBar,
            _ => Self::Unknown,
        }
    }

    #[inline]
    pub const fn is_wrapper_container(self) -> bool {
        matches!(self, Self::Pane | Self::Group | Self::Custom)
    }

    #[inline]
    pub const fn is_interactive_role(self) -> bool {
        matches!(
            self,
            Self::Button
                | Self::SplitButton
                | Self::Edit
                | Self::Document
                | Self::CheckBox
                | Self::RadioButton
                | Self::ComboBox
                | Self::ListItem
                | Self::MenuItem
                | Self::TabItem
                | Self::TreeItem
                | Self::Hyperlink
                | Self::Slider
                | Self::Spinner
                | Self::DataItem
                | Self::HeaderItem
        )
    }

    #[inline]
    pub const fn is_list_like(self) -> bool {
        matches!(self, Self::List | Self::DataGrid | Self::Table | Self::Tree)
    }

    #[inline]
    pub const fn is_list_item_like(self) -> bool {
        matches!(self, Self::ListItem | Self::DataItem | Self::TreeItem)
    }

    pub fn from_name_ci(s: &str) -> Option<Self> {
        let lower = s.trim().to_ascii_lowercase();
        Some(match lower.as_str() {
            "window" => Self::Window,
            "pane" => Self::Pane,
            "group" => Self::Group,
            "custom" => Self::Custom,
            "button" | "btn" => Self::Button,
            "splitbutton" => Self::SplitButton,
            "edit" | "input" | "textbox" => Self::Edit,
            "document" | "doc" => Self::Document,
            "text" | "label" => Self::Text,
            "checkbox" | "check" => Self::CheckBox,
            "radiobutton" | "radio" => Self::RadioButton,
            "combobox" | "combo" | "select" => Self::ComboBox,
            "list" => Self::List,
            "listitem" => Self::ListItem,
            "menu" => Self::Menu,
            "menubar" => Self::MenuBar,
            "menuitem" => Self::MenuItem,
            "tab" => Self::Tab,
            "tabitem" => Self::TabItem,
            "tree" => Self::Tree,
            "treeitem" => Self::TreeItem,
            "hyperlink" | "link" => Self::Hyperlink,
            "image" | "img" => Self::Image,
            "scrollbar" => Self::ScrollBar,
            "slider" => Self::Slider,
            "spinner" => Self::Spinner,
            "table" => Self::Table,
            "datagrid" => Self::DataGrid,
            "dataitem" => Self::DataItem,
            "header" => Self::Header,
            "headeritem" => Self::HeaderItem,
            "toolbar" => Self::ToolBar,
            "statusbar" => Self::StatusBar,
            "titlebar" => Self::TitleBar,
            "progressbar" => Self::ProgressBar,
            _ => return None,
        })
    }
}

/// Compact bitflags for UIA control patterns.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct PatternFlags(pub u16);

impl PatternFlags {
    pub const NONE: Self = Self(0);
    pub const INVOKE: Self = Self(1 << 0);
    pub const VALUE: Self = Self(1 << 1);
    pub const TOGGLE: Self = Self(1 << 2);
    pub const SELECTION_ITEM: Self = Self(1 << 3);
    pub const EXPAND_COLLAPSE: Self = Self(1 << 4);
    pub const SCROLL: Self = Self(1 << 5);
    pub const SCROLL_ITEM: Self = Self(1 << 6);
    pub const TEXT: Self = Self(1 << 7);
    pub const LEGACY_DEFAULT: Self = Self(1 << 8);

    #[inline]
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    #[inline]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    #[inline]
    pub const fn is_actionable(self) -> bool {
        (self.0
            & (Self::INVOKE.0
                | Self::VALUE.0
                | Self::TOGGLE.0
                | Self::SELECTION_ITEM.0
                | Self::EXPAND_COLLAPSE.0
                | Self::LEGACY_DEFAULT.0))
            != 0
    }

    /// Strict semantic patterns (excluding `LEGACY_DEFAULT`, which Chromium attaches to almost
    /// every empty container `Pane`/`Group`).
    #[inline]
    pub const fn has_semantic_action(self) -> bool {
        (self.0
            & (Self::INVOKE.0
                | Self::VALUE.0
                | Self::TOGGLE.0
                | Self::SELECTION_ITEM.0
                | Self::EXPAND_COLLAPSE.0))
            != 0
    }
}

/// Compact bitflags for node states.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct NodeState(pub u16);

impl NodeState {
    pub const NONE: Self = Self(0);
    pub const ENABLED: Self = Self(1 << 0);
    pub const OFFSCREEN: Self = Self(1 << 1);
    pub const FOCUSED: Self = Self(1 << 2);
    pub const FOCUSABLE: Self = Self(1 << 3);
    pub const PASSWORD: Self = Self(1 << 4);
    pub const CHECKED: Self = Self(1 << 5);
    pub const INDETERMINATE: Self = Self(1 << 6);
    pub const SELECTED: Self = Self(1 << 7);
    pub const EXPANDED: Self = Self(1 << 8);
    pub const COLLAPSED: Self = Self(1 << 9);
    pub const MODAL: Self = Self(1 << 10);
    pub const READONLY: Self = Self(1 << 11);

    #[inline]
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    #[inline]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

/// Raw node collected from Windows UIA (or loaded from a fixture JSON).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RawNode {
    /// Index of parent in the raw slice (`None` for root).
    pub parent: Option<usize>,
    /// UIA RuntimeId integers (empty if unavailable).
    pub runtime_id: Vec<i32>,
    pub role: ControlRole,
    pub name: CompactString,
    pub automation_id: CompactString,
    pub class_name: CompactString,
    pub framework_id: CompactString,
    pub value: Option<CompactString>,
    pub rect: Rect,
    pub patterns: PatternFlags,
    pub state: NodeState,
    pub source: NodeSource,
    /// Vertical scroll percentage `[0..=100]` when `ScrollPattern` is vertically scrollable.
    #[serde(default)]
    pub scroll_v_pct: Option<u8>,
}

impl RawNode {
    pub fn uia(parent: Option<usize>, role: ControlRole, name: impl Into<CompactString>, rect: Rect) -> Self {
        Self {
            parent,
            runtime_id: Vec::new(),
            role,
            name: name.into(),
            automation_id: CompactString::default(),
            class_name: CompactString::default(),
            framework_id: CompactString::default(),
            value: None,
            rect,
            patterns: PatternFlags::NONE,
            state: NodeState::ENABLED,
            source: NodeSource::Uia,
            scroll_v_pct: None,
        }
    }
}

/// Cache-friendly arena node stored in `TreeArena`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArenaNode {
    pub id: NodeId,
    pub runtime_key: u64,
    pub parent: u32,
    pub first_child: u32,
    pub next_sibling: u32,
    pub role: ControlRole,
    pub source: NodeSource,
    pub name: CompactString,
    pub automation_id: CompactString,
    pub class_name: CompactString,
    pub value: Option<CompactString>,
    pub rect: Rect,
    pub patterns: PatternFlags,
    pub state: NodeState,
    pub content_hash: u64,
    pub merkle_hash: u64,
    /// Non-zero when a massive list was summarized (count of omitted items).
    pub omitted_children: u32,
    /// Vertical scroll percentage `[0..=100]` when vertically scrollable.
    #[serde(default)]
    pub scroll_v_pct: Option<u8>,
}

impl ArenaNode {
    #[inline]
    pub fn is_interactive(&self) -> bool {
        self.source == NodeSource::Ocr
            || self.patterns.is_actionable()
            || self.role.is_interactive_role()
            || self.state.contains(NodeState::FOCUSABLE)
    }

    #[inline]
    pub fn has_text(&self) -> bool {
        !self.name.trim().is_empty()
            || self
                .value
                .as_deref()
                .is_some_and(|v| !v.trim().is_empty())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WindowInfo {
    pub id: CompactString,
    pub hwnd: isize,
    pub title: CompactString,
    pub process_name: CompactString,
    pub class_name: CompactString,
    pub pid: u32,
    pub rect: Rect,
    pub is_focused: bool,
    pub is_minimized: bool,
    pub is_elevated: bool,
    pub is_blocked: bool,
    pub block_reason: Option<CompactString>,
}
