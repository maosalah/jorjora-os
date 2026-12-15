//! Builders for the demo in-process app window content (files/settings/gallery).

use alloc::boxed::Box;

use crate::i18n::tr;
use crate::icon::Icon;
use crate::widget::{
    Button, Checkbox, DatePicker, Dropdown, Form, Group, Label, Layout, Panel, RadioGroup,
    Rect, Slider, Switch, TextInput, TimePicker, Widget,
};

use super::accent;
use super::palette::{SHELF_DIM, SHELF_TEXT};

fn at(mut w: Box<dyn Widget>, x: i32, y: i32, ww: u32, hh: u32) -> Box<dyn Widget> {
    w.set_bounds(Rect::new(x, y, ww, hh));
    w
}

/// Files app: a path input, a couple of entry rows, and action buttons.
pub(super) fn build_files() -> Box<dyn Widget> {
    let cw = 410u32;
    let mut p = Panel::new(Layout::Absolute);
    p.pad = 14;
    p.add(at(TextInput::new(tr("shell.demo_path")), 0, 0, cw, 32))
        .add(at(Label::colored("bin      home     etc      apps", SHELF_TEXT(), 2), 0, 48, cw, 18))
        .add(at(Label::colored("docs     media    tmp      usr", SHELF_TEXT(), 2), 0, 74, cw, 18))
        .add(at(Label::colored("system   services var      mnt", SHELF_TEXT(), 2), 0, 100, cw, 18))
        .add(at(Button::with_icon(tr("common.open"), Icon::Folder), 0, 140, 120, 34))
        .add(at(Button::new(tr("shell.demo_new")), 132, 140, 100, 34))
}


/// Widget gallery: one of every control + a grouped form.
pub(super) fn build_gallery() -> Box<dyn Widget> {
    let cw = 490u32;
    let mut p = Panel::new(Layout::Absolute);
    p.pad = 16;
    let form = Form::new(tr("shell.demo_submit"))
        .field(at(TextInput::new(tr("shell.demo_your_name")), 0, 0, 300, 32))
        .field(at(Checkbox::new(tr("shell.demo_agree"), false), 0, 0, 300, 24));
    p.add(at(Label::colored(tr("shell.demo_buttons"), accent(), 2), 0, 0, cw, 18))
        .add(at(Button::new(tr("common.default")), 0, 24, 110, 34))
        .add(at(Button::with_icon(tr("app.settings"), Icon::Settings), 120, 24, 150, 34))
        .add(at(Button::new(tr("shell.demo_primary")).primary(), 280, 24, 120, 34))
        .add(at(Checkbox::new(tr("shell.demo_checkbox"), true), 0, 72, 200, 24))
        .add(at(Switch::new(tr("shell.demo_switch"), true), 230, 68, 230, 28))
        .add(at(RadioGroup::new(&[tr("shell.demo_one"), tr("shell.demo_two"), tr("shell.demo_three")], 0), 0, 106, 200, 84))
        .add(at(Slider::new(tr("shell.demo_slider"), 50), 0, 198, cw, 28))
        .add(at(Label::colored(tr("shell.demo_select"), SHELF_DIM(), 2), 0, 238, 70, 18))
        .add(at(Dropdown::new(&["Alpha", "Beta", "Gamma"], 1), 80, 234, 200, 32))
        .add(at(TextInput::new(tr("shell.demo_type_here")), 0, 278, cw, 32))
        .add(at(DatePicker::new(2026, 6, 16), 0, 320, 170, 32))
        .add(at(TimePicker::new(14, 5), 190, 320, 130, 32))
        .add(at(Group::new(tr("shell.demo_sign_up"), form), 0, 366, cw, 170))
}
