//! Component / Instance 面板（lizard `component_panel.rs::instance_section`）。
//!
//! Design 标签里，header 之后、Position 之前：
//! - **Instance**：标题（Instance / Nested instance）+ Reset / Detach 按钮、主组件 swap 下拉、
//!   主组件描述、Expose 开关、组件属性（变体值 / 布尔 / 文本 / 实例互换）。
//! - **Component / Component set**：属性列表（每行带设置按钮 → 通用弹窗编辑名称/默认值），
//!   属性下附「当前变体」（组件的变体属性值 / 组件集的变体属性概览）。
//!
//! 属性设置走 `WindowState::component_property`（通用弹窗卡 + Setting 行），不再用行下内联框。
//! 全部走冻结通用控件与列表行编辑器池，没有新建控件。

use super::data::{BindingData, ComponentData, ComponentDef, ComponentProp, PanelData};
use super::sections::{bindable, icon_cmd, icon_row, open_detached_with, pick_dropdown, slot, window_open_button};
use crate::panels::{Cmd, RightFields, RowEditCtx};
use crate::widgets::{
    Icon, IconButton, PanelSection, block_row, field_row, field_row_full, field_row_full_trailing, pt, rgba, sublabel_row, tokens,
};
use figcraft_doc::NodeId;
use figcraft_i18n::tr;
use gpui::{App, Context, Div, IntoElement, Render, SharedString, Window, div, prelude::*, px};
use serde_json::{Value, json};

/// Component / Instance 节（`None` = 选中的不是组件相关节点）。
pub(crate) fn section(f: &RightFields, d: &PanelData, cx: &mut App, n: &mut usize) -> Option<PanelSection> {
    // 组件内 / 实例内的普通图层：显示属性绑定与覆盖（lizard 的 text_value_ui /
    // visibility_value_ui / scoped_property_row / overrides_ui）。之前这里直接 `?` 返回 None，
    // 所以选组件里的图层什么都不显示。
    let Some(c) = d.component.as_ref() else {
        if let Some(b) = d.binding.as_ref() {
            return Some(binding_section(f, b));
        }
        // 多选主组件 → 「Combine as variants」（lizard `combine_ui`）。
        if !d.combine_ids.is_empty() {
            return Some(combine_section(f, d));
        }
        return None;
    };
    if c.is_instance {
        // 嵌在主组件里的实例：实例属性之外，还要能把它「显示哪个组件」绑到 instanceSwap 属性上
        // （lizard `scoped_property_row(mainComponent)`）。这一行只存在于 `binding_section`，
        // 而走到这里时 `d.component` 一定是 Some，之前就整行丢了。
        return Some(instance_section(f, d, c, d.binding.as_ref(), cx, n));
    }
    if !c.editable_description {
        return None;
    }
    // lizard-main `component_panel.rs::instance_section` 的分派：
    // - 变体（属于 set 的 Component）→ `variant_ui`：Component values 矩阵 + Current variant，
    //   **不显示** 属性定义列表（Properties）。用户图1：选变体时应展示 current variant。
    // - 组件集 / 独立组件 → `properties_ui`：只有属性栏（Properties）。用户图2。
    if c.set_id.is_some() && !c.owner_is_set {
        return Some(variant_section(f, c, cx, n));
    }
    Some(properties_section(f, c, cx, n))
}

/// 选中变体（严格对齐 GitHub lizard main `variant_ui`）：
///   ① Component values：每个变体属性的候选值概览（lizard 用 `matrix_ui` 值表窗口；
///      Monet 暂无值表 UI，先按「属性 → 候选值」列出，不拼成一行）。
///   ② 分隔线 + "Current variant" 标题（带「Go to component set」按钮）。
///   ③ 每属性一行：**属性名可改**（`component.editProperty {newName}`）+ **值可输入/选**（`setVariantValue`），
///      对应 lizard 的 inline text_field + TextFieldWithPresets。之前是静态名 + 下拉，且与 ① 重复。
fn variant_section(f: &RightFields, c: &ComponentData, cx: &mut App, n: &mut usize) -> PanelSection {
    let t = tokens();
    let variant_id = c.main_id.unwrap_or(NodeId(0));
    let set = c.set_id.unwrap_or(NodeId(0));
    // 变体面板只显示 Current variant：标题行留空，避免多出一个 "Component"。
    let mut sec = PanelSection::new(SharedString::from(String::new()));

    // ② Current variant 标题 + 「Go to component set」按钮（选中该 set）。
    let go = icon_cmd(Icon::ComponentSet, "select.set", json!({ "ids": [set.0] }), f, false);
    sec = sec.child(field_row_full_trailing(
        div().text_size(pt(11.0)).text_color(rgba(t.text)).child(tr("Current variant")),
        vec![go.into_any_element()],
    ));
    if c.own_variant_props.is_empty() {
        sec = sec.child(field_row_full(div().text_size(pt(11.0)).text_color(rgba(t.text_secondary)).child(tr("No variant properties"))));
    }

    // ③ 每属性：属性名可改 + 值下拉（lizard `variant_ui` 的 TextFieldWithPresets）。
    for (name, values, current) in &c.own_variant_props {
        let name_edit = f.row_field(
            cx,
            slot(n),
            name,
            RowEditCtx {
                cmd: "component.editProperty",
                params: json!({ "id": set.0, "name": name }),
                key: "newName",
                scale: 1.0,
                string_value: true,
                paint: None,
                nest: None,
                nest_key: None,
                map: None,
                paint_color: None,
            },
        );
        // 候选值下拉：选中即 `component.setVariantValue`（改这个变体的名字段），
        // 与 lizard 的预设值菜单一致。
        let rows: Vec<(String, &'static str, Value)> = values
            .iter()
            .map(|v| (v.clone(), "component.setVariantValue", json!({ "id": variant_id.0, "property": name, "value": v })))
            .collect();
        // The value itself stays a free-text field (the baseline let users type any value);
        // the dropdown beside it keeps the existing values as presets, as the egui
        // TextFieldWithPresets control does.
        let value_edit = f.row_field(
            cx,
            slot(n),
            current,
            RowEditCtx {
                cmd: "component.setVariantValue",
                params: json!({ "id": variant_id.0, "property": name }),
                key: "value",
                scale: 1.0,
                string_value: true,
                paint: None,
                nest: None,
                nest_key: None,
                map: None,
                paint_color: None,
            },
        );
        let dd = pick_dropdown(f, "", 20.0, rows);
        sec = sec.child(field_row_full(
            div().flex().flex_row().items_center().gap(pt(6.0)).w_full()
                .child(div().w(px(84.0)).flex_none().child(name_edit))
                .child(div().flex_1().min_w(px(0.0)).child(value_edit))
                .child(div().w(px(20.0)).flex_none().child(dd)),
        ));
    }
    sec
}

/// 选中组件集 / 独立组件（lizard `properties_ui`）：只有属性栏（描述 + Properties + 属性行）。
fn properties_section(f: &RightFields, c: &ComponentData, cx: &mut App, n: &mut usize) -> PanelSection {
    // lizard `instance_section`: ComponentSet 直接进入 `properties_ui` —— 标题由 Design panel
    // header 画，这里**没有** description 输入框（之前我塞了一个在 Properties 上面，是错的）。
    let t = tokens();
    let sec = PanelSection::new(c.title);
    // egui `component_panel.rs::description_ui`：组件 / 组件集自己的描述可编辑，提交
    // `node.set {description}`。现在是 3 行多行输入（按失焦 / Enter 提交），并限制 10000 字符。
    let owner = c.main_id.unwrap_or(NodeId(0));
    let desc = f.row_field_multiline(
        cx,
        slot(n),
        &c.description,
        RowEditCtx {
            cmd: "node.set",
            params: json!({}),
            key: "description",
            scale: 1.0,
            string_value: true,
            paint: None,
            nest: None,
            nest_key: None,
            map: Some(std::rc::Rc::new(move |text: &str| {
                let value: String = text.chars().take(10_000).collect();
                Some(json!({ "id": owner.0, "props": { "description": value } }))
            })),
            paint_color: None,
        },
        3,
    );
    desc.update(cx, |te, _| {
        te.set_placeholder(tr("Describe how and when to use this component"));
    });
    let sec = sec.child(sublabel_row(tr("Description"))).child(crate::widgets::block_row(div().w_full().h(px(72.0)).child(desc)));
    let sec = property_rows(f, c, cx, n).into_iter().fold(sec, |s, row| s.child(row));
    // 变体值冲突警告（lizard `variant_conflicts`：同一组合出现多个变体时给黄条）。
    let sec = if c.variant_conflicts.is_empty() {
        sec
    } else {
        sec.child(field_row_full(
            div()
                .text_size(pt(11.0))
                .text_color(rgba(t.warning))
                .child(tr("Some variants have the same property values: give each one a unique combination")),
        ))
    };
    sec
}

/// 组件的 Properties 节（严格对齐 GitHub brava-group/lizard main 的 `properties_ui`）：
/// - 变体属性：从节点名字解析（`c.variants`），不在 PropDef 里 —— 之前漏了这一节，
///   导致点 + 加的 Variant 属性命令成功、UI 却纹丝不动。
/// - 共享属性：从 `c.defs` 读，按 Text/Boolean/InstanceSwap/Slot 排序。
/// 每行一个 PropertyController 式控件：类型图标 + 行内可改名 + 值 + 设置/删除按钮。
fn property_rows(f: &RightFields, c: &ComponentData, cx: &mut App, n: &mut usize) -> Vec<crate::widgets::FieldRow> {
    let owner = c.main_id.unwrap_or(NodeId(0));
    let t = tokens();
    let mut out: Vec<crate::widgets::FieldRow> = Vec::new();
    out.push(field_row_full_trailing(
        div().text_size(pt(11.0)).text_color(rgba(t.text)).child(tr("Properties")),
        vec![add_property_button(f, c)],
    ));

    // ── ① 变体属性（Figma `properties_ui` 的 variants 循环）────────────────────
    // 一行：拖拽把手（左侧类型图标）+ 可改名 + 设置（Edit property）+ 删除；值摘要画在下一行，
    // 值的改名 / 新增全在 Edit property 窗口里（上游 `prop_edit_window`，与 Figma 一致）。
    // 拖左侧图标可排序（上游 `ListDrag` + `component.editProperty {index}`；只在变体属性之间排，
    // 共享属性保持引擎顺序 —— Figma 的 Component properties 也是拖动把手重排）。
    let drag_state = f.variant_prop_drag.clone();
    if !cx.has_active_drag() {
        // 松手在列表外 / Esc：GPUI 的拖动已经结束，清掉残留的插入线。
        *drag_state.borrow_mut() = None;
    }
    let drag_now = drag_state.borrow().clone();
    let variant_count = c.variants.len();
    // 真正的落点（拖到自身前后 = 不动，不画线）。
    let drop_slot = drag_now.as_ref().and_then(|s| {
        let slot = s.insert_before?;
        if slot == s.from || slot == s.from + 1 {
            None
        } else {
            Some(slot)
        }
    });
    for (i, (name, values)) in c.variants.iter().enumerate() {
        // 默认值：默认变体（左上角）里该属性自己的值。候选值列表的顺序与默认变体无关，
        // 拿 `values.first()` 会显示一个根本不是默认变体的值（CodeRabbit PR #18）。
        let default = c.variant_defaults.get(name).cloned().or_else(|| values.first().cloned()).unwrap_or_default();
        let name_edit = f.row_field(
            cx,
            slot(n),
            name,
            RowEditCtx {
                cmd: "component.editProperty",
                params: json!({ "id": owner.0, "name": name }),
                key: "newName",
                scale: 1.0,
                string_value: true,
                paint: None,
                nest: None,
                nest_key: None,
                map: None,
                paint_color: None,
            },
        );
        let edit = property_edit_button(
            f,
            owner.0,
            name,
            "variant",
            default,
            values.clone(),
            Vec::new(),
            Vec::new(),
            c.component_candidates.clone(),
        );
        let delete = icon_cmd(Icon::Minus, "component.deleteProperty", json!({ "id": owner.0, "name": name }), f, false);
        // 拖动把手：只有左侧 14 pt 图标区能起拖，名字输入框 / 右侧按钮不受影响（Figma 同）。
        let grip_drag = drag_state.clone();
        let grip = div()
            .id(("variant-prop-grip", i as u64))
            .flex_none()
            .w(px(14.0))
            .h_full()
            .flex()
            .items_center()
            .justify_center()
            .cursor(gpui::CursorStyle::OpenHand)
            .on_drag(VariantPropDrag { from: i, name: SharedString::from(name.clone()) }, move |d, _offset, _window, cx| {
                *grip_drag.borrow_mut() = Some(VariantPropDragState { from: d.from, insert_before: None });
                cx.new(|_| VariantPropGhost { name: d.name.clone() })
            })
            .child(crate::widgets::icon::paint(Icon::ComponentSet, rgba(t.text_secondary), 14.0));
        // Figma 的属性行是**单行灰底胶囊**：`◇ Property 1 · 文本, base, Variant3`。
        // 名字与值同一行、值前缀一个 `·`，没有第二行值摘要（Figma 右栏 240pt 宽时行高 28）。
        let values_text = values.join(", ");
        let header = div()
            .w_full()
            .h(px(28.0))
            .flex()
            .flex_row()
            .items_center()
            .gap(pt(6.0))
            .pl(pt(6.0))
            .pr(pt(6.0))
            .rounded(pt(5.0))
            .bg(rgba(t.field))
            .hover(|s| s.bg(rgba(t.hover)))
            .child(grip)
            .child(div().w(px(84.0)).flex_none().h_full().flex().items_center().child(name_edit))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(pt(3.0))
                    .child(div().flex_none().text_size(pt(10.0)).text_color(rgba(t.text_secondary)).child("·"))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_size(pt(10.0))
                            .text_color(rgba(t.text_secondary))
                            .child(SharedString::from(values_text)),
                    ),
            )
            .child(edit)
            .child(delete);
        // 整块（标题行 + 值摘要）都是落点：拖到块的上下半区决定插在它前 / 后。
        let move_state = drag_state.clone();
        let drop_state = drag_state.clone();
        let drop_cmds = f.cmds.clone();
        let mut block = div()
            .id(("variant-prop-block", i as u64))
            .relative()
            .w_full()
            .flex()
            .flex_col()
            .pb(px(6.0))
            .when(drag_now.as_ref().is_some_and(|s| s.from == i), |d| d.opacity(0.45))
            .on_drag_move::<VariantPropDrag>(move |ev, window, _cx| {
                // Figma 单行胶囊以行中线为界：上半插到本行之前，下半插到之后。
                let after = ev.event.position.y > ev.bounds.origin.y + px(14.0);
                let insert = if after { i + 1 } else { i };
                let mut st = move_state.borrow_mut();
                if let Some(s) = st.as_mut()
                    && s.insert_before != Some(insert)
                {
                    s.insert_before = Some(insert);
                    drop(st);
                    window.refresh();
                }
            })
            .on_drop::<VariantPropDrag>(move |d, window, _cx| {
                let Some(st) = drop_state.borrow_mut().take() else { return };
                let Some(slot) = st.insert_before else { return };
                // 插槽是「全列表下标」；去掉被拖的那一项后，才是引擎要的 `index`
                // （`order.retain(...)` 再 `insert(index)`，见 engine props.rs）。
                if slot != st.from && slot != st.from + 1 {
                    let index = if slot > st.from { slot - 1 } else { slot };
                    drop_cmds.push(Cmd {
                        id: "component.editProperty",
                        params: Some(json!({ "id": owner.0, "name": d.name.to_string(), "index": index })),
                    });
                }
                window.refresh();
            })
            .child(header);
        // 插入线画在两块之间：落在第 i 块上沿，或最后一块的下沿（2 pt 强调色，与列表拖动一致）。
        if drop_slot == Some(i) {
            block = block.child(div().absolute().left(px(8.0)).right(px(8.0)).top(px(-1.0)).h(px(2.0)).bg(rgba(t.accent)));
        }
        if drop_slot == Some(variant_count) && i + 1 == variant_count {
            block = block.child(div().absolute().left(px(8.0)).right(px(8.0)).bottom(px(-1.0)).h(px(2.0)).bg(rgba(t.accent)));
        }
        out.push(block_row(block));
    }

    // ── ② 共享属性（lizard `shared` 循环）───────────────────────────────────────
    // variant 定义在节点名字里、已由 ① 承载，这里只画非 variant 的 PropDef。
    let mut shared: Vec<_> = c.defs.iter().filter(|d| d.kind != "variant").collect();
    shared.sort_by_key(|d| match d.kind {
        "text" => 0u8,
        "boolean" => 1,
        "instanceSwap" => 2,
        "slot" => 3,
        _ => 4,
    });
    for def in shared {
        let name_edit = f.row_field(
            cx,
            slot(n),
            &def.name,
            RowEditCtx {
                cmd: "component.editProperty",
                params: json!({ "id": owner.0, "name": def.name }),
                key: "newName",
                scale: 1.0,
                string_value: true,
                paint: None,
                nest: None,
                nest_key: None,
                map: None,
                paint_color: None,
            },
        );
        let icon = match def.kind {
            "boolean" => Icon::Boolean,
            "text" => Icon::Text,
            "instanceSwap" => Icon::Instance,
            "slot" => Icon::Slot,
            _ => Icon::ComponentSet,
        };
        // 行内值控件：Boolean 复选框 / Text 输入框 / InstanceSwap 下拉 / Slot 静态。
        let value: gpui::AnyElement = match def.kind {
            "boolean" => {
                let on = def.default == tr("True");
                checkbox_cmd(on, false, "component.editProperty", json!({ "id": owner.0, "name": def.name, "default": !on }), f)
            }
            "text" => f
                .row_field(
                    cx,
                    slot(n),
                    &def.default,
                    RowEditCtx {
                        cmd: "component.editProperty",
                        params: json!({ "id": owner.0, "name": def.name }),
                        key: "default",
                        scale: 1.0,
                        string_value: true,
                        paint: None,
                        nest: None,
                        nest_key: None,
                        map: None,
                        paint_color: None,
                    },
                )
                .into_any_element(),
            // instanceSwap 默认值：带搜索的组件列表（组件多时必须能搜）。
            "instanceSwap" => {
                let trigger = format!("idef-{}", def.name);
                let is_open = f.popups().is_open(&trigger);
                let popups = f.popups();
                let cmds = f.cmds.clone();
                let dname = def.name.clone();
                let rows: Vec<crate::popovers::Row> = def
                    .options
                    .iter()
                    .map(|(label, id)| {
                        crate::popovers::Row::new(
                            label.clone(),
                            "component.editProperty",
                            json!({ "id": owner.0, "name": dname.clone(), "default": id }),
                        )
                    })
                    .collect();
                let trig2 = trigger.clone();
                let shown = def.default.clone();
                window_open_button(&trigger, Icon::Instance, is_open, move |window, cx| {
                    let top = crate::popovers::anchored_top(&trig2, window);
                    let trig3 = trig2.clone();
                    let popups = popups.clone();
                    let cmds = cmds.clone();
                    let rows = rows.clone();
                    let dname = dname.clone();
                    open_detached_with(popups, trig3, Some(top), cx, move |anchor, cx| {
                        crate::popovers::WindowState::component_search(cmds.clone(), cx, dname.clone(), rows.clone(), anchor)
                    })
                })
                .into_any_element()
            }
            _ => div().text_size(pt(11.0)).text_color(rgba(t.text_secondary)).child(SharedString::from(def.default.clone())).into_any_element(),
        };
        let settings = property_edit_button(
            f,
            owner.0,
            &def.name,
            def.kind,
            def.default.clone(),
            Vec::new(),
            def.options.clone(),
            def.preferred.clone(),
            c.component_candidates.clone(),
        );
        let delete = icon_cmd(Icon::Minus, "component.deleteProperty", json!({ "id": owner.0, "name": def.name }), f, false);
        let mut line = div().flex().flex_row().items_center().gap(pt(8.0)).w_full();
        line = line
            .child(crate::widgets::icon::paint_in_slot(icon, 14.0, Some(rgba(t.text_secondary))))
            .child(div().w(px(84.0)).flex_none().child(name_edit))
            .child(div().flex_1().min_w(px(0.0)).child(value));
        out.push(field_row_full_trailing(line, vec![settings, delete.into_any_element()]));
    }

    // 还没有任何属性：给一行说明（Figma：Add properties to make instances configurable）。
    if c.variants.is_empty() && c.defs.iter().all(|d| d.kind == "variant") {
        out.push(field_row_full(
            div()
                .pt(pt(2.0))
                .text_size(pt(10.0))
                .text_color(rgba(t.text_secondary))
                .child(tr("Add properties to make instances configurable")),
        ));
    }

    // ── ③ Add variant（Figma：独立主组件也可以，引擎会先把它包成只含自己的组件集）────
    if c.can_add_variant {
        let add_variant = icon_cmd(
            Icon::Plus,
            "component.addVariant",
            json!({ "id": owner.0 }),
            f,
            false,
        );
        out.push(field_row_full_trailing(
            div().text_size(pt(11.0)).text_color(rgba(t.text_secondary)).child(tr("Add variant")),
            vec![add_variant.into_any_element()],
        ));
    }
    out
}

/// 属性行的「Edit property」按钮：打开 `WindowState::component_property` 小窗。
///
/// 变体属性与共享属性的这一颗按钮完全一样，只有传入的属性数据不同；窗口里的 Name / Default /
/// Values / Preferred 由 `ComponentPropertyInit` 一份数据驱动，右栏不再各写一套字段。
#[allow(clippy::too_many_arguments)]
fn property_edit_button(
    f: &RightFields,
    owner: u64,
    name: &str,
    kind: &'static str,
    default: String,
    values: Vec<String>,
    options: Vec<(String, u64)>,
    preferred: Vec<u64>,
    candidates: Vec<(NodeId, String)>,
) -> gpui::AnyElement {
    // 一个组件同时只开一个属性窗口（Figma 也是单窗）：trigger 只按 owner 区分，
    // 换一条属性点开就替换掉旧的，改名后也不会因为 trigger 变了而出现两个窗口。
    let trigger = format!("component-prop-{owner}");
    let is_open = f.popups().is_open(&trigger);
    let popups = f.popups();
    let cmds = f.cmds.clone();
    let name = name.to_string();
    let trig2 = trigger.clone();
    let candidates: Vec<(String, u64)> = candidates.iter().map(|(id, n)| (n.clone(), id.0)).collect();
    window_open_button(&trigger, Icon::Settings, is_open, move |window, cx| {
        let top = crate::popovers::anchored_top(&trig2, window);
        let trig3 = trig2.clone();
        let popups = popups.clone();
        let cmds = cmds.clone();
        let init = crate::popovers::ComponentPropertyInit {
            owner,
            name: name.clone(),
            kind,
            default: default.clone(),
            values: values.clone(),
            options: options.clone(),
            preferred: preferred.clone(),
            candidates: candidates.clone(),
        };
        open_detached_with(popups, trig3, Some(top), cx, move |anchor, cx| {
            crate::popovers::WindowState::component_property(cmds.clone(), cx, init.clone(), anchor)
        })
    })
}

/// 生成一个不与现有属性重名的名字（引擎 `component.addProperty` 拒绝重名）。
fn unique_prop_name(used: &[String]) -> String {
    let base = tr("Property");
    if !used.iter().any(|n| n == &base) {
        return base.to_string();
    }
    let mut i = 2;
    loop {
        let name = format!("{} {}", base, i);
        if !used.iter().any(|n| n == &name) {
            return name;
        }
        i += 1;
    }
}

/// + 按钮：弹菜单选属性类型，推 `component.addProperty`（引擎已有命令）。
fn add_property_button(f: &RightFields, c: &ComponentData) -> gpui::AnyElement {
    let owner = c.main_id.unwrap_or(NodeId(0));
    let cmds = f.cmds.clone();
    let key = "component-add-property";
    let root = f.root.clone();
    let t = tokens();
    let candidates: Vec<(String, u64)> = c.component_candidates.iter().map(|(id, name)| (name.clone(), id.0)).collect();
    let add_popups = f.popups();
    let used_names: Vec<String> = c.defs.iter().map(|d| d.name.clone()).chain(c.variants.iter().map(|(n, _)| n.clone())).collect();
    // 纯图标按钮：用带锚点能力的 IconButton（照抄 Dropdown 的探针机制）。
    let anchor = crate::widgets::dropdown::menu_anchor(key);
    let btn = crate::widgets::icon_button::IconButton::new(Icon::Plus)
        .size(24.0)
        .id(SharedString::from(format!("window-open-{key}")))
        .menu(key)
        .on_click_at(move |rect, _window, cx: &mut App| {
            let Some(root) = root.clone() else { return };
            let candidates = candidates.clone();
            let used_names = used_names.clone();
            // 弹窗锚点用按钮自己的矩形（`on_click_at` 给的窗口坐标），不再靠鼠标位置。
            let dialog_anchor = gpui::point(rect.origin.x + rect.size.width, rect.origin.y);
            let add_popups = add_popups.clone();
            // Slot creation stays on the Frame row's "Make slot" flow: the component-level
            // add menu has no Frame to bind, and engine add_prop requires a `layer`, so a Slot
            // row here could only ever fail ("a slot is a frame inside the component").
            let rows: Vec<crate::widgets::menu::MenuRow> = [("Variant", "variant"), ("Text", "text"), ("Boolean", "boolean"), ("Instance swap", "instanceSwap")]
                .into_iter()
                .map(|(label, ty)| crate::widgets::menu::MenuRow::row(tr(label)).key(ty))
                .collect();
            let cmds = cmds.clone();
            let on_pick = std::rc::Rc::new(move |ty: &str, _window: &mut gpui::Window, cx: &mut App| {
                // lizard `add_property_menu`：Variant 点一下直接建、不弹窗；其余 4 种
                // (Text/Boolean/Instance swap/Slot) 才写 draft 打开带 Create 按钮的弹窗。
                if ty == "variant" {
                    cmds.push(crate::panels::Cmd {
                        id: "component.addProperty",
                        params: Some(json!({ "id": owner.0, "name": unique_prop_name(&used_names), "type": "variant", "default": "Default" })),
                    });
                    return;
                }
                let trigger = format!("component-create-property-{}", ty);
                let top = dialog_anchor.y;
                let base = match ty {
                    "variant" => tr("Variant"),
                    "text" => tr("Text"),
                    "boolean" => tr("Boolean"),
                    "instanceSwap" => tr("Instance"),
                    _ => tr("Slot"),
                };
                let name = if used_names.iter().any(|n| n == &base.to_string()) { unique_prop_name(&used_names) } else { base.to_string() };
                let kind: &'static str = match ty {
                    "variant" => "variant",
                    "text" => "text",
                    "boolean" => "boolean",
                    "instanceSwap" => "instanceSwap",
                    _ => "slot",
                };
                let cmds = cmds.clone();
                let candidates = candidates.clone();
                let add_popups = add_popups.clone();
                crate::panels::right::sections::open_detached_with(add_popups, &trigger, Some(top), cx, move |anchor, cx| {
                    crate::popovers::WindowState::component_property_create(
                        cmds.clone(),
                        cx,
                        owner.0,
                        kind,
                        name.clone(),
                        candidates.clone(),
                        anchor,
                    )
                });
            });
            let anchor = anchor.clone();
            root.update(cx, move |cv, cx| cv.open_menu_fit(anchor, rect, rows, on_pick, cx));
        });
    btn.into_any_element()
}

/// 属性下面的「当前变体」：组件/组件集列出了变体属性 → 每个属性的默认值/候选。
fn current_variant_rows(f: &RightFields, c: &ComponentData) -> Vec<crate::widgets::FieldRow> {
    let owner = c.main_id.unwrap_or(NodeId(0));
    let mut out: Vec<crate::widgets::FieldRow> = Vec::new();
    out.push(field_row_full(div().text_size(pt(11.0)).text_color(rgba(tokens().text_secondary)).child(tr("Current variant"))));
    for (name, values) in &c.variants {
        // Figma：属性名小字在左，下拉在右（本机 Figma 126 实测，不是上下排列）。
        let label = div()
            .w(px(84.0))
            .flex_none()
            .text_size(pt(11.0))
            .text_color(rgba(tokens().text_secondary))
            .child(SharedString::from(name.clone()));
        let current = c.variant_defaults.get(name).cloned().or_else(|| values.first().cloned()).unwrap_or_default();
        let rows: Vec<(String, &'static str, Value)> = values
            .iter()
            .map(|v| (v.clone(), "component.editProperty", json!({ "id": owner.0, "name": name, "default": v })))
            .collect();
        let dd = pick_dropdown(f, current, 0.0, rows);
        out.push(field_row_full(div().flex().flex_row().items_center().gap(pt(8.0)).child(label).child(dd)));
    }
    out
}

fn instance_section(
    f: &RightFields,
    d: &PanelData,
    c: &ComponentData,
    binding: Option<&BindingData>,
    cx: &mut App,
    n: &mut usize,
) -> PanelSection {
    let t = tokens();
    // 多选实例：只出共有的属性；主组件 / Overrides / Detach 都是单实例操作，多选时不画。
    if c.multi {
        let mut sec = PanelSection::new(SharedString::from(c.title));
        if c.props.is_empty() {
            sec = sec.child(field_row_full(
                div().text_size(pt(11.0)).text_color(rgba(t.text_secondary)).child(tr("No shared properties")),
            ));
        } else {
            sec = sec.child(sublabel_row(tr("Properties")));
            for p in &c.props {
                sec = sec.child(instance_prop_row(f, d, c, None, cx, n, p));
            }
        }
        return sec;
    }
    let reset = icon_cmd(Icon::Rotate, "component.resetInstance", json!({}), f, false);
    // lizard `instance_ui` 头部：Dots 菜单（Go to main / Push changes / Restore / Reset / Detach）
    // + Detach + Reset。之前只有 Reset / Detach，pushChanges 完全没有入口。
    let mut trail: Vec<gpui::AnyElement> = vec![instance_more_button(f, c)];
    trail.push(reset.into_any_element());
    if !c.nested {
        trail.push(icon_cmd(Icon::Detach, "component.detach", json!({}), f, false).into_any_element());
    }
    let mut sec = PanelSection::new(SharedString::from(c.title)).header_trail(icon_row(trail));

    // ── 主组件（swap 下拉）+ 「去主组件 / 恢复主组件」──
    let swap_rows: Vec<(String, &'static str, Value)> =
        c.components.iter().map(|(id, name)| (name.clone(), "instance.swap", json!({ "component": id }))).collect();
    let main_dd = pick_dropdown(f, c.main_name.clone(), 0.0, swap_rows);
    let mut main_trail: Vec<IconButton> = Vec::new();
    if c.missing {
        main_trail.push(icon_cmd(Icon::Component, "component.restoreMain", json!({}), f, true));
    } else {
        main_trail.push(icon_cmd(Icon::Component, "component.goToMain", json!({}), f, false));
    }
    sec = sec.child(field_row(vec![main_dd.into_any_element()], main_trail));

    // ── 主组件描述（次要文字）──
    if !c.description.is_empty() {
        sec = sec.child(field_row_full(
            div().w_full().text_size(pt(11.0)).text_color(rgba(t.text_secondary)).child(SharedString::from(c.description.clone())),
        ));
    }

    // ── 嵌在主组件里的实例：把属性暴露给实例 ──
    if c.nested_in_main {
        let expose = icon_cmd(Icon::Check, "component.exposeInstance", json!({ "exposed": !c.exposed }), f, c.exposed);
        sec = sec.child(field_row(vec![plain_label(tr("Expose properties to instances"))], vec![expose]));
    }

    // ── 组件属性 ──
    if !c.props.is_empty() {
        sec = sec.child(sublabel_row(tr("Properties")));
    }
    for p in &c.props {
        sec = sec.child(instance_prop_row(f, d, c, None, cx, n, p));
    }
    // 暴露属性的嵌套实例（lizard `exposed_copies`）：名字小标题 + 它们各自的属性行。
    // 之前这块完全没接，实例里暴露的嵌套实例属性在右栏看不到。
    for (copy, name, props) in &c.exposed_instances {
        sec = sec.child(field_row_full(
            div().mt(pt(6.0)).text_size(pt(11.0)).text_color(rgba(t.text)).child(SharedString::from(name.clone())),
        ));
        for p in props {
            // 打在这个嵌套副本上，不是外层选中的实例：属性名可能只有它才有。
            sec = sec.child(instance_prop_row(f, d, c, Some(*copy), cx, n, p));
        }
    }
    // 嵌在主组件里的实例：主组件绑定行（lizard `scoped_property_row(mainComponent)`）。
    if let Some(b) = binding.filter(|b| b.show_main_component_row) {
        sec = sec.child(bind_row(f, b, "mainComponent", tr("Instance"), "instanceSwap", String::new()));
    }
    sec
}

/// 实例属性的一行（lizard `instance_props` 的 row）：类型图标 + 属性名 + 值控件。
fn instance_prop_row(
    f: &RightFields,
    d: &PanelData,
    c: &ComponentData,
    // 属性写在哪个实例上：外层选中的实例为 None（引擎按选中项走）；暴露属性的嵌套副本传它自己的 id，
    // 否则引擎会在外层实例的主组件里找同名属性（找不到就报 unknown property）。
    target: Option<NodeId>,
    cx: &mut App,
    n: &mut usize,
    p: &ComponentProp,
) -> crate::widgets::FieldRow {
    let t = tokens();
    // `instance.setProperties` 的 `ids` 只在明确指定目标时给。
    let ids = target.map(|id| json!([id.0]));
    let p_icon = match p.kind {
        "boolean" => Icon::Boolean,
        "text" => Icon::Text,
        "variant" => Icon::ComponentSet,
        "swap" => Icon::Instance,
        "slot" => Icon::Slot,
        _ => Icon::ComponentSet,
    };
    let label = div()
        .w(px(84.0))
        .flex_none()
        .flex()
        .flex_row()
        .items_center()
        .gap(pt(6.0))
        .child(crate::widgets::icon::paint_in_slot(p_icon, 14.0, Some(rgba(t.text_secondary))))
        .child(SharedString::from(p.name.clone()));
    let control: gpui::AnyElement = match p.kind {
        "boolean" => checkbox_cmd(
            p.value == "true",
            p.mixed,
            "instance.setProperties",
            json!({ "ids": ids.clone(), "properties": { p.name.clone(): p.value != "true" } }),
            f,
        ),
        "text" => {
            let field = f.row_field(
                cx,
                slot(n),
                &p.value,
                RowEditCtx {
                    cmd: "instance.setProperties",
                    params: json!({ "ids": ids.clone() }),
                    key: "value",
                    scale: 1.0,
                    string_value: true,
                    paint: None,
                    nest: Some("properties"),
                    nest_key: Some(p.name.clone()),
                    map: None,
                    paint_color: None,
                },
            );
            // Mixed：输入框留空、用 placeholder 提示（提交空串不改任何实例，见引擎 coerce）。
            let placeholder = if p.mixed { tr("Mixed") } else { "" };
            field.update(cx, |te, _| te.set_placeholder(placeholder));
            field.into_any_element()
        }
        "variant" => {
            let rows: Vec<(String, &'static str, Value)> = p
                .options
                .iter()
                .map(|(label, value)| {
                    (label.clone(), "instance.setProperties", json!({ "ids": ids.clone(), "properties": { p.name.clone(): value.clone() } }))
                })
                .collect();
            let shown = if p.mixed { tr("Mixed").to_string() } else { p.value.clone() };
            pick_dropdown(f, shown, 0.0, rows).into_any_element()
        }
        // swap：带搜索的组件列表（lizard `swap_picker` / `comp_search`）。组件多时
        // 平铺下拉根本没法用（图标库几百个组件），所以换成搜索窗。
        "swap" => {
            let trigger = format!("swap-{}", p.name);
            let is_open = f.popups().is_open(&trigger);
            let popups = f.popups();
            let cmds = f.cmds.clone();
            let pname = p.name.clone();
            let rows: Vec<crate::popovers::Row> = p
                .options
                .iter()
                .map(|(label, value)| {
                    crate::popovers::Row::new(
                        label.clone(),
                        "instance.setProperties",
                        json!({ "ids": ids.clone(), "properties": { pname.clone(): value.clone() } }),
                    )
                })
                .collect();
            let trig2 = trigger.clone();
            let shown = p.value.clone();
            window_open_button(&trigger, Icon::Instance, is_open, move |window, cx| {
                let top = crate::popovers::anchored_top(&trig2, window);
                let trig3 = trig2.clone();
                let popups = popups.clone();
                let cmds = cmds.clone();
                let rows = rows.clone();
                let pname = pname.clone();
                open_detached_with(popups, trig3, Some(top), cx, move |anchor, cx| {
                    crate::popovers::WindowState::component_search(cmds.clone(), cx, pname.clone(), rows.clone(), anchor)
                })
            })
            .into_any_element()
        }
        "slot" => slot_fill_control(f, c, p),
        _ => div().text_size(pt(11.0)).text_color(rgba(t.text_secondary)).child(SharedString::from(p.value.clone())).into_any_element(),
    };
    // Instance properties are variable-backed in lizard: boolean → Boolean variables, text /
    // variant → String variables. The engine key is `componentProperties/<name>`.
    let bind_key = format!("componentProperties/{}", p.name);
    let control = match p.kind {
        "boolean" => bindable(f, bind_key.clone(), d.bound.get(&bind_key).map(String::as_str), &d.bool_variables, control),
        "text" | "variant" => {
            bindable(f, bind_key.clone(), d.bound.get(&bind_key).map(String::as_str), &d.text_variables, control)
        }
        _ => control,
    };
    let line = div().flex().flex_row().items_center().gap(pt(8.0)).w_full().child(label).child(div().flex_1().min_w(px(0.0)).child(control));
    field_row_full(line)
}

/// 实例头部的 More 菜单（lizard `instance_ui` 的 `Icon::Dots`）：
/// Go to main component / Push changes to main / Restore main / Reset all changes / Detach。
/// pushChanges 之前没有任何 UI 入口。
fn instance_more_button(f: &RightFields, c: &ComponentData) -> gpui::AnyElement {
    let root = f.root.clone();
    let cmds = f.cmds.clone();
    let t = tokens();
    let missing = c.missing;
    let nested = c.nested;
    let node = c.main_id.map(|i| i.0).unwrap_or(0);
    let instance_node = c.instance_id.unwrap_or(NodeId(0));
    div()
        .id("window-open-instance-more")
        .size(pt(24.0))
        .rounded(pt(5.0))
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .hover(|s| s.bg(rgba(t.hover)))
        .child(crate::widgets::icon::paint(Icon::Menu, rgba(t.icon), 16.0))
        .on_mouse_down(gpui::MouseButton::Left, move |_e, window, cx: &mut App| {
            let Some(root) = root.clone() else { return };
            let p = window.mouse_position();
            let anchor = gpui::Bounds { origin: p, size: gpui::size(px(0.0), px(0.0)) };
            let mut items: Vec<(&'static str, &'static str)> = Vec::new();
            if !missing {
                items.push(("Go to main component", "goToMain"));
                items.push(("Push changes to main component", "pushChanges"));
            }
            if missing && !nested {
                items.push(("Restore main component", "restoreMain"));
            }
            items.push(("Reset all changes", "resetInstance"));
            if !nested {
                items.push(("Detach instance", "detach"));
            }
            let rows: Vec<crate::widgets::menu::MenuRow> =
                items.iter().map(|(label, key)| crate::widgets::menu::MenuRow::row(tr(*label)).key(*key)).collect();
            let cmds = cmds.clone();
            let on_pick = std::rc::Rc::new(move |key: &str, _w: &mut gpui::Window, _cx: &mut App| {
                let id = instance_node.0;
                let (cmd, params): (&'static str, Value) = match key {
                    "goToMain" => ("component.goToMain", json!({ "id": id })),
                    "pushChanges" => ("component.pushChanges", json!({ "id": id })),
                    "restoreMain" => ("component.restoreMain", json!({ "id": id })),
                    "resetInstance" => ("component.resetInstance", json!({ "ids": [id] })),
                    "detach" => ("component.detach", json!({ "ids": [id] })),
                    _ => return,
                };
                let _ = node;
                cmds.push(crate::panels::Cmd { id: cmd, params: Some(params) });
            });
            root.update(cx, |cv, cx| cv.open_menu(anchor, Some(220.0), rows, on_pick, cx));
        })
        .into_any_element()
}

/// 多选主组件时的「Combine as variants」按钮（lizard `combine_ui`）。
fn combine_section(f: &RightFields, d: &PanelData) -> PanelSection {
    let t = tokens();
    let ids: Vec<u64> = d.combine_ids.iter().map(|i| i.0).collect();
    let label = tr("Combine as variants");
    let btn = div()
        .id("combine-as-variants")
        .h(pt(24.0))
        .px(pt(10.0))
        .rounded(pt(5.0))
        .flex()
        .items_center()
        .gap(pt(6.0))
        .cursor_pointer()
        .hover(|s| s.bg(rgba(t.hover)))
        .child(crate::widgets::icon::paint_in_slot(Icon::ComponentSet, 14.0, Some(rgba(t.icon))))
        .child(div().text_size(pt(11.0)).text_color(rgba(t.text)).child(SharedString::from(label)))
        .on_mouse_down(gpui::MouseButton::Left, {
            let cmds = f.cmds.clone();
            move |_e, _w, _cx| {
                cmds.push(crate::panels::Cmd { id: "component.combineVariants", params: Some(json!({ "ids": ids.clone() })) });
            }
        });
    PanelSection::new(tr("Component")).child(field_row_full(btn))
}

/// 组件内 / 实例内图层的属性绑定与覆盖（lizard `component_panel.rs` 末尾）：
/// - 在实例里 → Overrides 节（每组一行 + 单组重置 + 全部重置）。
/// - 在组件里 → Component property 节：Visible / Text / Instance / Slot 各一行的绑定下拉。
fn binding_section(f: &RightFields, b: &BindingData) -> PanelSection {
    let t = tokens();
    let mut sec = PanelSection::new(tr("Component property"));

    // ── Slot（选中实例里的槽，lizard `slot_section`）────────────────────────────
    // 显示槽的属性名 + 填充下拉（preferred 组件在前 + 全部组件 + Reset slot）。
    if b.in_instance && b.is_slot {
        let name = b.slot_name.clone().unwrap_or_default();
        sec = sec.child(field_row_full(
            div().flex().flex_row().items_center().gap(pt(6.0))
                .child(crate::widgets::icon::paint_in_slot(Icon::Slot, 14.0, Some(rgba(t.text_secondary))))
                .child(div().text_size(pt(11.0)).text_color(rgba(t.text)).child(SharedString::from(name.clone()))),
        ));
        let edited = b.overrides.iter().any(|g| g == "slot");
        let label = if edited { tr("Own content").to_string() } else { tr("Default content").to_string() };
        let mut rows: Vec<(String, &'static str, Value)> = b
            .components
            .iter()
            .map(|(cid, cname)| (cname.clone(), "instance.slotInsert", json!({ "id": b.node.0, "component": cid.0 })))
            .collect();
        rows.push((tr("Reset slot").to_string(), "instance.resetSlot", json!({ "id": b.node.0 })));
        let dd = pick_dropdown(f, label, 0.0, rows);
        sec = sec.child(field_row_full(div().flex().flex_row().items_center().gap(pt(8.0)).w_full().pl(pt(20.0)).child(dd)));
    }

    // ── Overrides（实例内图层）──────────────────────────────────────────────
    if b.in_instance && !b.overrides.is_empty() {
        let reset_all = icon_cmd(Icon::Rotate, "component.resetOverride", json!({ "id": b.node.0 }), f, false);
        sec = sec.child(field_row_full_trailing(
            div().text_size(pt(11.0)).text_color(rgba(t.text)).child(tr("Overrides")),
            vec![reset_all.into_any_element()],
        ));
        for g in &b.overrides {
            let reset = icon_cmd(Icon::Close, "component.resetOverride", json!({ "id": b.node.0, "group": g }), f, false);
            sec = sec.child(field_row_full_trailing(
                div().text_size(pt(11.0)).text_color(rgba(t.text_secondary)).child(SharedString::from(override_group_label(g))),
                vec![reset.into_any_element()],
            ));
        }
        return sec;
    }

    if b.in_instance {
        return sec;
    }

    // ── Visible 绑定（所有组件内图层，lizard `visibility_value_ui`）───────────
    sec = sec.child(bind_row(f, b, "visible", tr("Visible"), "boolean", b.visible.to_string()));
    // ── Text 绑定（文本图层，lizard `text_value_ui`）────────────────────────
    if b.kind == "text" {
        sec = sec.child(bind_row(f, b, "characters", tr("Text content"), "text", String::new()));
    }
    // ── Instance 绑定（嵌套实例，lizard `scoped_property_row(mainComponent)`）─
    if b.show_main_component_row {
        sec = sec.child(bind_row(f, b, "mainComponent", tr("Instance"), "instanceSwap", String::new()));
    }
    // ── Slot 绑定（Frame，lizard `scoped_property_row(slot)` → Make slot / Remove slot）─
    if b.show_slot_row {
        let label = if b.is_slot { tr("Slot") } else { tr("Convert to slot") };
        sec = sec.child(bind_row(f, b, "slot", label, "slot", b.slot_name.clone().unwrap_or_default()));
    }
    sec
}

/// 一行绑定控件：字段标签 + 下拉（列出类型匹配的属性、解除绑定、创建属性；slot 另有 Make/Remove）。
fn bind_row(
    f: &RightFields,
    b: &BindingData,
    field: &'static str,
    label: &'static str,
    ty: &'static str,
    current: String,
) -> crate::widgets::FieldRow {
    let t = tokens();
    let bound = b.bound.iter().find(|(k, _)| k == field).map(|(_, v)| v.clone());
    let shown = bound.clone().unwrap_or_else(|| current.clone());
    let shown = if shown.is_empty() { tr("Not bound").to_string() } else { shown };
    let mut rows: Vec<(String, &'static str, Value)> = Vec::new();
    // 类型匹配的属性。
    for (name, kind) in &b.props {
        if *kind == ty {
            rows.push((name.clone(), "component.bindProperty", json!({ "layer": b.node.0, "field": field, "property": name })));
        }
    }
    if ty == "slot" {
        if b.is_slot {
            rows.push((tr("Remove slot").to_string(), "component.removeSlot", json!({ "id": b.node.0 })));
        } else {
            rows.push((tr("Make slot").to_string(), "component.makeSlot", json!({ "id": b.node.0 })));
        }
    } else {
        // 新建一个同类型属性并绑到本图层（lizard `Create property…`）。
        rows.push((tr("Create property").to_string(), "component.addProperty", json!({ "id": b.node.0, "name": label, "type": ty })));
        if bound.is_some() {
            rows.push((tr("Detach property").to_string(), "component.bindProperty", json!({ "layer": b.node.0, "field": field, "property": null })));
        }
    }
    let dd = pick_dropdown(f, shown, 0.0, rows);
    field_row(
        vec![div().w(px(84.0)).flex_none().text_size(pt(11.0)).text_color(rgba(t.text_secondary)).child(SharedString::from(label)).into_any_element(),
             dd.into_any_element()],
        Vec::<gpui::AnyElement>::new(),
    )
}

/// 覆盖组的显示名（lizard `group_label`）。
fn override_group_label(g: &str) -> String {
    match g {
        "fills" => tr("Fill"),
        "strokes" => tr("Stroke"),
        "effects" => tr("Effects"),
        "opacity" => tr("Opacity & blend"),
        "visible" => tr("Visibility"),
        "name" => tr("Layer name"),
        "corners" => tr("Corner radius"),
        "characters" => tr("Text content"),
        "textStyle" => tr("Text style"),
        "padding" => tr("Padding"),
        "gap" => tr("Gap"),
        "alignment" => tr("Alignment"),
        "grids" => tr("Layout grids"),
        "exports" => tr("Export settings"),
        "interactions" => tr("Interactions"),
        "size" => tr("Size"),
        "resizing" => tr("Resizing"),
        "position" => tr("Position"),
        "component" => tr("Swapped instance"),
        "props" => tr("Instance properties"),
        "slot" => tr("Slot content"),
        other => other,
    }
    .to_string()
}

/// 实例里一个 slot 属性的填充控件（lizard `slot_fill`）：显示「Empty / Default content / N layers」，
/// 下拉列出 preferred 组件 + 全部组件（`instance.slotInsert`），已编辑时再给「Reset slot」。
fn slot_fill_control(f: &RightFields, c: &ComponentData, p: &ComponentProp) -> gpui::AnyElement {
    let t = tokens();
    let label = if !p.slot_edited {
        if p.slot_layers == 0 { tr("Empty").to_string() } else { tr("Default content").to_string() }
    } else {
        format!("{} layers", p.slot_layers)
    };
    let Some(slot_id) = p.slot_id else {
        // 找不到实例里的槽副本（主组件里没有对应 frame）：只读显示当前状态。
        return div().text_size(pt(11.0)).text_color(rgba(t.text_secondary)).child(SharedString::from(label)).into_any_element();
    };
    // preferred 组件排前面，其余组件随后（与 lizard 的分组顺序一致）。
    let mut ordered: Vec<&(NodeId, String)> =
        p.preferred.iter().filter_map(|id| c.components.iter().find(|(cid, _)| cid.0 == *id)).collect();
    for comp in &c.components {
        if !ordered.iter().any(|(cid, _)| cid == &comp.0) {
            ordered.push(comp);
        }
    }
    let mut rows: Vec<(String, &'static str, Value)> = ordered
        .into_iter()
        .map(|(cid, name)| (name.clone(), "instance.slotInsert", json!({ "id": slot_id.0, "component": cid.0 })))
        .collect();
    if p.slot_edited {
        rows.push((tr("Reset slot").to_string(), "instance.resetSlot", json!({ "id": slot_id.0 })));
    }
    pick_dropdown(f, label, 0.0, rows).into_any_element()
}

/// 变体属性拖动排序的载荷：`from` 是属性在 `c.variants` 里的下标。
struct VariantPropDrag {
    from: usize,
    name: SharedString,
}

/// 拖动排序的落点状态：`insert_before` 是「全列表插槽」下标（0..=n，插在第 i 项之前），
/// 只在本次拖动有效；松手时换算成引擎 `editProperty` 的 `index`。
#[derive(Clone, Debug)]
pub(crate) struct VariantPropDragState {
    pub from: usize,
    pub insert_before: Option<usize>,
}

/// 拖动时跟着指针的幽灵：类型图标 + 属性名（Figma / 上游 `drag_ghost` 的小胶囊）。
struct VariantPropGhost {
    name: SharedString,
}

impl Render for VariantPropGhost {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let t = tokens();
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(pt(6.0))
            .px(pt(8.0))
            .py(pt(4.0))
            .rounded(pt(5.0))
            .bg(rgba(t.panel))
            .border_1()
            .border_color(rgba(t.accent))
            .child(crate::widgets::icon::paint(Icon::ComponentSet, rgba(t.text_secondary), 12.0))
            .child(div().text_size(pt(11.0)).text_color(rgba(t.text)).child(self.name.clone()))
    }
}

/// 布尔属性的勾选框（lizard `widgets::checkbox`）：方框 + 勾 + True/False。
/// GPUI 没有通用 checkbox 控件，这里按项目现有图标按钮的尺寸画一个。
fn checkbox_cmd(on: bool, mixed: bool, cmd: &'static str, params: Value, f: &RightFields) -> gpui::AnyElement {
    let cmds = f.cmds.clone();
    let t = tokens();
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(pt(6.0))
        .cursor_pointer()
        .on_mouse_down(gpui::MouseButton::Left, move |_e, _w, _cx| {
            cmds.push(crate::panels::Cmd { id: cmd, params: Some(params.clone()) });
        })
        .child(
            div()
                .size(pt(14.0))
                .rounded(pt(3.0))
                .flex()
                .items_center()
                .justify_center()
                .when(on, |d| d.bg(rgba(t.accent)))
                .when(!on, |d| d.border_1().border_color(rgba(t.border)))
                .when(on && !mixed, |d| d.child(crate::widgets::icon::paint(Icon::Check, rgba(t.text), 10.0)))
                .when(mixed, |d| d.child(crate::widgets::icon::paint(Icon::Minus, rgba(t.text), 10.0))),
        )
        .child(div().text_size(pt(11.0)).text_color(rgba(t.text)).child(SharedString::from(if mixed {
            tr("Mixed")
        } else if on {
            tr("True")
        } else {
            tr("False")
        })))
        .into_any_element()
}

fn plain_label(text: &'static str) -> Div {
    let t = tokens();
    div().flex_1().min_w(px(0.0)).text_size(pt(11.0)).text_color(rgba(t.text)).child(SharedString::from(text))
}

#[cfg(test)]
mod tests {
    use super::unique_prop_name;

    #[test]
    fn variant_value_edit_rewrites_only_its_segment() {
        use super::super::data::variant_name_with_value;
        assert_eq!(variant_name_with_value("Size=Large, State=Hover", "Size", "Small"), "Size=Small, State=Hover");
        assert_eq!(variant_name_with_value("Size=Large, State=Hover", "State", "Press"), "Size=Large, State=Press");
        // 名字里没有该属性时追加。
        assert_eq!(variant_name_with_value("Size=Large", "State", "On"), "Size=Large, State=On");
    }

    #[test]
    fn new_property_name_never_collides_with_existing() {
        let base = figcraft_i18n::tr("Property");
        assert_eq!(unique_prop_name(&[]), base);
        assert_eq!(unique_prop_name(&[base.to_string()]), format!("{} 2", base));
        assert_eq!(unique_prop_name(&[base.to_string(), format!("{} 2", base)]), format!("{} 3", base));
        // 非连续占用也跳过（删过属性后留下的空号不复用，行为确定即可）。
        assert_eq!(unique_prop_name(&[base.to_string(), format!("{} 3", base)]), format!("{} 2", base));
    }
}
