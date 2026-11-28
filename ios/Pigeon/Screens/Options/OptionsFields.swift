import SwiftUI

// The setting primitives: `SettingField` draws one setting of any kind but rows, `RowsField` a
// setting made of rows. Each edits a value in the record through a `Binding<JSON>` (nil-free:
// `.null` is absent), so the draft is the record itself and the diff bar is its diff.

/// One setting: text, mono text, choice, toggle, list or placement, with its hint and problem.
struct SettingField: View {
    let setting: OptionsSetting
    @Binding var value: JSON
    var disabled = false
    /// What is wrong with the value as it stands, if anything.
    var problem: String?
    /// Whether the value differs from the approved record.
    var changed = false
    /// Called with a chosen choice, so its `change` can join the write.
    var onChoose: (OptionsChoice?) -> Void = { _ in }

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            control
            if let problem {
                Text(problem).font(Theme.Fonts.meta).foregroundStyle(Theme.bad)
                    .fixedSize(horizontal: false, vertical: true)
            } else if !setting.hint.isEmpty {
                Text(setting.hint).font(Theme.Fonts.meta).foregroundStyle(Theme.muted)
                    .fixedSize(horizontal: false, vertical: true)
            }
        }
        .disabled(disabled)
        .padding(.vertical, 2)
    }

    @ViewBuilder
    private var control: some View {
        if let why = setting.unavailable {
            VStack(alignment: .leading, spacing: 4) {
                label
                Text(why).font(Theme.Fonts.meta).foregroundStyle(Theme.muted)
                    .fixedSize(horizontal: false, vertical: true)
            }
        } else {
            editor
        }
    }

    @ViewBuilder
    private var editor: some View {
        switch setting.kind {
        case "multi":
            VStack(alignment: .leading, spacing: 4) {
                label
                MultiField(setting: setting, value: $value)
            }
        case "toggle":
            Toggle(isOn: Binding(
                // A row's toggle may come back as the text "true".
                get: { value.bool == true || value.string == "true" },
                set: { value = OptionsEdit.toggle($0) ?? .null })
            ) { label }
        case "choice", "placement":
            choice
        case "list":
            VStack(alignment: .leading, spacing: 4) {
                label
                ListField(setting: setting, value: $value)
            }
        case "text":
            VStack(alignment: .leading, spacing: 4) {
                label
                TextField(setting.optional ? "Optional" : setting.label, text: Binding(
                    get: { value.text ?? "" },
                    set: { value = OptionsEdit.text($0) ?? .null }))
                    .font(setting.mono ? Theme.Fonts.idBody : Theme.Fonts.body)
                    .textInputAutocapitalization(.never)
                    .autocorrectionDisabled()
                    .foregroundStyle(changed ? Theme.accent : Theme.ink)
            }
        default:
            // A kind this app does not know yet: its value, read-only, never an editor.
            VStack(alignment: .leading, spacing: 4) {
                label
                Text(value.isNull ? "Not set" : (value.text ?? value.compactText))
                    .font(Theme.Fonts.id).foregroundStyle(Theme.ink2)
                    .lineLimit(3).textSelection(.enabled)
                Text("Change this in the web console.").font(Theme.Fonts.meta).foregroundStyle(Theme.muted)
            }
        }
    }

    private var label: some View {
        HStack(spacing: 6) {
            Text(setting.label).font(Theme.Fonts.body).foregroundStyle(Theme.ink)
            if changed { StatusPill("Changed", tone: .accent) }
        }
    }

    /// A segmented control for up to four choices, else a menu.
    @ViewBuilder
    private var choice: some View {
        // Shown and compared by `value`; the record gets the choice's `json`.
        let current = setting.choices.first { $0.matches(value) }?.value ?? value.text ?? ""
        let binding = Binding<String>(
            get: { current },
            set: { v in
                let chosen = setting.choices.first { $0.value == v }
                value = chosen.map { $0.recordValue ?? .null } ?? OptionsEdit.text(v) ?? .null
                onChoose(chosen)
            })
        if setting.choices.count <= 4 && !setting.choices.isEmpty {
            VStack(alignment: .leading, spacing: 6) {
                label
                Picker(setting.label, selection: binding) {
                    if !setting.choices.contains(where: { $0.value == current }) {
                        Text(current.isEmpty ? "None" : current).tag(current)
                    }
                    ForEach(setting.choices) { Text($0.label).tag($0.value) }
                }
                .pickerStyle(.segmented)
            }
        } else {
            Picker(selection: binding) {
                if !setting.choices.contains(where: { $0.value == current }) {
                    Text(current.isEmpty ? "Choose" : current).tag(current)
                }
                ForEach(setting.choices) { Text($0.label).tag($0.value) }
            } label: {
                label
            }
            .pickerStyle(.menu)
        }
    }
}

/// A list setting: comma-separated in the field, an array in the record. Keeps its own text
/// while typing, so a trailing comma is not swallowed.
private struct ListField: View {
    let setting: OptionsSetting
    @Binding var value: JSON
    @State private var text = ""

    var body: some View {
        TextField(setting.optional ? "Optional, comma-separated" : "Comma-separated", text: $text)
            .font(setting.mono ? Theme.Fonts.idBody : Theme.Fonts.body)
            .textInputAutocapitalization(.never)
            .autocorrectionDisabled()
            .onAppear { text = OptionsEdit.listText(value) }
            .onChange(of: text) { _, t in value = OptionsEdit.list(t) ?? .null }
            .onChange(of: value) { _, v in
                if (OptionsEdit.list(text) ?? .null) != v { text = OptionsEdit.listText(v) }
            }
    }
}

/// A setting made of rows (a list, or a map keyed by its `key` column): each row's columns as
/// fields, Remove, and Add while under `max`.
struct RowsField: View {
    let setting: OptionsSetting
    @Binding var value: JSON
    /// The approved value, to mark what changed.
    let approved: JSON
    var disabled = false

    private var rows: [JSON] { OptionsEdit.rows(value, map: setting.map, key: setting.key) }
    private var approvedRows: [JSON] { OptionsEdit.rows(approved, map: setting.map, key: setting.key) }
    private var noun: String { setting.label.lowercased() }

    var body: some View {
        let list = rows
        ForEach(Array(list.indices), id: \.self) { i in
            VStack(alignment: .leading, spacing: 8) {
                ForEach(setting.columns) { column in
                    let v = OptionsEdit.value(list[i], column.recordPath)
                    let was = approvedRows.indices.contains(i)
                        ? OptionsEdit.value(approvedRows[i], column.recordPath) : JSON.null
                    SettingField(
                        setting: column,
                        value: cell(i, column),
                        disabled: disabled,
                        problem: OptionsEdit.problem(column, v),
                        changed: v != was)
                }
                if !disabled {
                    Button("Remove", role: .destructive) { remove(i) }
                        .buttonStyle(RowButtonStyle(.danger))
                }
            }
            .padding(.vertical, 4)
        }
        if list.isEmpty {
            MutedNoteRow("None yet.")
        }
        if !disabled, setting.max == 0 || list.count < setting.max {
            Button {
                write(list + [.object([:])])
            } label: {
                Label("Add \(singular)", systemImage: "plus")
            }
        }
    }

    /// "Redirects" → "redirect", for Add.
    private var singular: String {
        noun.hasSuffix("s") ? String(noun.dropLast()) : noun
    }

    private func cell(_ i: Int, _ column: OptionsSetting) -> Binding<JSON> {
        Binding(
            get: {
                let list = rows
                return list.indices.contains(i) ? OptionsEdit.value(list[i], column.recordPath) : .null
            },
            set: { v in
                var list = rows
                guard list.indices.contains(i) else { return }
                list[i] = OptionsEdit.row(list[i], column.recordPath, v.present)
                write(list)
            })
    }

    private func remove(_ i: Int) {
        var list = rows
        list.remove(at: i)
        write(list)
    }

    private func write(_ list: [JSON]) {
        value = OptionsEdit.rowsValue(list, map: setting.map, key: setting.key) ?? .null
    }
}

/// A `multi` setting: several choices, each on or off; the record holds the chosen choices'
/// values as an array (absent when none).
private struct MultiField: View {
    let setting: OptionsSetting
    @Binding var value: JSON

    var body: some View {
        let chosen = OptionsEdit.chosen(setting, value)
        Menu {
            ForEach(setting.choices) { c in
                Toggle(c.label, isOn: Binding(
                    get: { chosen.contains(c.value) },
                    set: { on in
                        var next = chosen
                        if on { next.insert(c.value) } else { next.remove(c.value) }
                        value = OptionsEdit.multiValue(setting, next) ?? .null
                    }))
            }
        } label: {
            HStack {
                Text(summary(chosen))
                    .font(Theme.Fonts.body)
                    .foregroundStyle(chosen.isEmpty ? Theme.muted : Theme.ink)
                    .lineLimit(2)
                    .multilineTextAlignment(.leading)
                Spacer(minLength: 4)
                Image(systemName: "chevron.up.chevron.down").font(.footnote).foregroundStyle(Theme.muted)
            }
        }
    }

    private func summary(_ chosen: Set<String>) -> String {
        let labels = setting.choices.filter { chosen.contains($0.value) }.map(\.label)
        return labels.isEmpty ? (setting.optional ? "None" : "Choose") : labels.joined(separator: ", ")
    }
}

/// A `modes` setting: one choice whose options each write several record fields. Each mode
/// shows its hint; one that cannot be chosen yet shows why and stays disabled.
struct ModesField: View {
    let setting: OptionsSetting
    /// The chosen mode's value.
    let selected: String?
    var disabled = false
    var problem: String?
    let onChoose: (OptionsChoice) -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            Text(setting.label).font(Theme.Fonts.body).foregroundStyle(Theme.ink)
            if let why = setting.unavailable {
                Text(why).font(Theme.Fonts.meta).foregroundStyle(Theme.muted)
                    .fixedSize(horizontal: false, vertical: true)
            } else {
                ForEach(setting.choices) { mode in
                    Button {
                        onChoose(mode)
                    } label: {
                        HStack(alignment: .firstTextBaseline, spacing: 10) {
                            Image(systemName: mode.value == selected ? "largecircle.fill.circle" : "circle")
                                .foregroundStyle(mode.value == selected ? Theme.accent : Theme.muted)
                            VStack(alignment: .leading, spacing: 2) {
                                Text(mode.label).font(Theme.Fonts.body).foregroundStyle(Theme.ink)
                                if let hint = mode.hint, !hint.isEmpty {
                                    Text(hint).font(Theme.Fonts.meta).foregroundStyle(Theme.muted)
                                        .fixedSize(horizontal: false, vertical: true)
                                }
                                if let why = mode.why {
                                    Text(why).font(Theme.Fonts.meta).foregroundStyle(Theme.warn)
                                        .fixedSize(horizontal: false, vertical: true)
                                }
                            }
                            Spacer(minLength: 0)
                        }
                        .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)
                    .disabled(disabled || mode.why != nil)
                    .accessibilityAddTraits(mode.value == selected ? .isSelected : [])
                }
            }
            if let problem {
                Text(problem).font(Theme.Fonts.meta).foregroundStyle(Theme.bad)
                    .fixedSize(horizontal: false, vertical: true)
            } else if !setting.hint.isEmpty {
                Text(setting.hint).font(Theme.Fonts.meta).foregroundStyle(Theme.muted)
                    .fixedSize(horizontal: false, vertical: true)
            }
        }
        .padding(.vertical, 2)
    }
}
