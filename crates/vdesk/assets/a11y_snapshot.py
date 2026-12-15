#!/usr/bin/python3
"""Emit a bounded, pruned AT-SPI snapshot for vdesk's native service."""

import json
import math
import signal
import sys

import pyatspi


MAX_NODES = 800
MAX_VISITED = 6_000
MAX_DEPTH = 48
MAX_TEXT = 2_000
MAX_ABS_COORD = 100_000

PRUNABLE_ROLES = frozenset(
    {
        "filler",
        "grouping",
        "image",
        "layered pane",
        "notification",
        "panel",
        "redundant object",
        "root pane",
        "scroll pane",
        "section",
        "separator",
        "split pane",
        "unknown",
        "viewport",
    }
)

EMPTY_CONTAINER_ROLES = frozenset(
    {
        "frame",
        "header",
        "landmark",
        "list",
        "list item",
        "menu",
        "table",
        "table row",
        "tool bar",
    }
)

SIGNIFICANT_STATES = frozenset(
    {
        "active",
        "checked",
        "editable",
        "expanded",
        "focused",
        "indeterminate",
        "invalid entry",
        "modal",
        "pressed",
        "read only",
        "required",
        "selected",
    }
)

VALUE_ROLES = frozenset({"progress bar", "scroll bar", "slider", "spin button"})


def clean(value, limit=512):
    return str(value or "").replace("\x00", "").replace("\ufffc", "").strip()[:limit]


def states(node):
    try:
        return [clean(pyatspi.stateToString(value), 64) for value in node.getState().getStates()]
    except Exception:
        return []


def actions(node):
    try:
        interface = node.queryAction()
        return [clean(interface.getName(index), 128) for index in range(interface.nActions)]
    except Exception:
        return []


def text(node):
    try:
        interface = node.queryText()
        raw = interface.getText(0, min(interface.characterCount, MAX_TEXT))
        return clean(raw, MAX_TEXT)
    except Exception:
        return ""


def value_text(node, role):
    if role not in VALUE_ROLES:
        return ""
    try:
        interface = node.queryValue()
        current = float(interface.currentValue)
        minimum = float(interface.minimumValue)
        maximum = float(interface.maximumValue)
    except Exception:
        return ""
    if not math.isfinite(current):
        return ""
    if math.isfinite(minimum) and math.isfinite(maximum) and minimum < maximum:
        return f"{current:g} ({minimum:g}..{maximum:g})"
    return f"{current:g}"


def bounds(node):
    try:
        value = node.queryComponent().getExtents(pyatspi.DESKTOP_COORDS)
        if (
            value.width <= 0
            or value.height <= 0
            or abs(value.x) > MAX_ABS_COORD
            or abs(value.y) > MAX_ABS_COORD
        ):
            return None
        return {"x": value.x, "y": value.y, "width": value.width, "height": value.height}
    except Exception:
        return None


def intersects_desktop(node_bounds, width, height):
    if node_bounds is None or width is None or height is None:
        return True
    return (
        node_bounds["x"] < width
        and node_bounds["x"] + node_bounds["width"] > 0
        and node_bounds["y"] < height
        and node_bounds["y"] + node_bounds["height"] > 0
    )


def is_active_toplevel(role, name, child_states):
    return "active" in child_states and (role != "window" or bool(name))


def select_targets(desktop, scope, desktop_width, desktop_height):
    active_apps = []
    inactive_apps = []
    for index in range(desktop.childCount):
        try:
            app = desktop[index]
            child_count = app.childCount
        except Exception:
            continue
        active_children = []
        inactive_children = []
        for child_index in range(child_count):
            try:
                child = app[child_index]
                role = clean(child.getRoleName(), 128)
                name = clean(child.name)
            except Exception:
                continue
            child_states = states(child)
            if "showing" not in child_states:
                continue
            if not intersects_desktop(bounds(child), desktop_width, desktop_height):
                continue
            if is_active_toplevel(role, name, child_states):
                active_children.append(child)
            else:
                inactive_children.append(child)
        if active_children:
            active_apps.append((app, active_children, inactive_children))
        elif inactive_children:
            inactive_apps.append((app, inactive_children))

    if scope == "active" and active_apps:
        return [(app, active_children) for app, active_children, _ in active_apps]
    targets = [
        (app, active_children + inactive_children)
        for app, active_children, inactive_children in active_apps
    ]
    targets.extend(inactive_apps)
    return targets


def is_document_subtree(node, depth=0, budget=None):
    if budget is None:
        budget = [32]
    if budget[0] <= 0:
        return False
    budget[0] -= 1
    try:
        role = clean(node.getRoleName(), 128)
    except Exception:
        return False
    if role == "document web":
        return True
    if depth >= 5 or role not in PRUNABLE_ROLES:
        return False
    try:
        count = node.childCount
    except Exception:
        return False
    for index in range(count):
        if budget[0] <= 0:
            return False
        try:
            child = node[index]
        except Exception:
            continue
        if "showing" not in states(child):
            continue
        if is_document_subtree(child, depth + 1, budget):
            return True
    return False


def order_children(children, in_document):
    if in_document or len(children) <= 1:
        return children
    chrome = []
    docs = []
    for child in children:
        if is_document_subtree(child):
            docs.append(child)
        else:
            chrome.append(child)
    return chrome + docs


def is_redundant_static(role, name, description, node_text, node_states, parent):
    if role != "static":
        return False
    if description or (SIGNIFICANT_STATES & set(node_states)):
        return False
    own_label = name or node_text
    if not own_label:
        return True
    if parent is None:
        return False
    if own_label == parent["name"]:
        return True
    return bool(parent["text"]) and own_label in parent["text"]


def should_keep(role, name, description, node_text, node_states, parent):
    if role == "application":
        return True
    if is_redundant_static(role, name, description, node_text, node_states, parent):
        return False
    if role not in PRUNABLE_ROLES:
        return True
    if name or description or node_text:
        return True
    return bool(SIGNIFICANT_STATES & set(node_states))


def prune_empty_containers(app_nodes):
    nodes = app_nodes
    while True:
        by_id = {node["id"]: node for node in nodes}
        parents = {node["parent_id"] for node in nodes if node["parent_id"] is not None}
        kept = []
        for node in nodes:
            is_leaf = node["id"] not in parents
            has_label = bool(node["name"] or node["description"] or node["text"])
            if is_leaf and not has_label:
                if node["role"] == "document web" and node["bounds"] is None:
                    parent = by_id.get(node["parent_id"])
                    if (
                        parent is not None
                        and not parent["name"]
                        and "active" not in parent["states"]
                    ):
                        continue
                if node["role"] in EMPTY_CONTAINER_ROLES and not (
                    SIGNIFICANT_STATES & set(node["states"])
                ):
                    continue
            kept.append(node)
        if len(kept) == len(nodes):
            return kept
        nodes = kept


def renumber_nodes(nodes):
    id_map = {}
    for index, node in enumerate(nodes, start=1):
        new_id = f"n{index}"
        id_map[node["id"]] = new_id
        node["id"] = new_id
        if node["parent_id"] is not None:
            node["parent_id"] = id_map.get(node["parent_id"])
    return nodes


def parse_optional_dimension(index):
    if len(sys.argv) <= index:
        return None
    try:
        value = int(sys.argv[index])
    except ValueError:
        return None
    return value if value > 0 else None


def main():
    signal.alarm(5)
    scope = sys.argv[1] if len(sys.argv) > 1 else "all"
    desktop_width = parse_optional_dimension(2)
    desktop_height = parse_optional_dimension(3)
    desktop = pyatspi.Registry.getDesktop(0)
    nodes = []
    truncated = False
    visited = 0

    for app, toplevel_children in select_targets(desktop, scope, desktop_width, desktop_height):
        if len(nodes) >= MAX_NODES or visited >= MAX_VISITED:
            truncated = True
            break
        try:
            app_role = clean(app.getRoleName(), 128) or "application"
            app_name = clean(app.name)
            app_description = clean(app.description)
        except Exception:
            continue
        visited += 1
        app_id = f"n{len(nodes) + 1}"
        app_record = {
            "id": app_id,
            "parent_id": None,
            "role": app_role,
            "name": app_name,
            "description": app_description,
            "text": text(app),
            "bounds": bounds(app),
            "states": states(app),
            "actions": actions(app),
        }
        app_nodes = [app_record]
        pending = [
            (child, app_id, 1, app_record, False) for child in reversed(toplevel_children)
        ]
        while pending:
            node, parent_id, depth, parent_record, in_document = pending.pop()
            if len(nodes) + len(app_nodes) >= MAX_NODES or visited >= MAX_VISITED:
                truncated = True
                break
            visited += 1
            try:
                role = clean(node.getRoleName(), 128)
                name = clean(node.name)
                description = clean(node.description)
            except Exception:
                continue
            node_states = states(node)
            if "showing" not in node_states:
                continue
            node_text = text(node) or value_text(node, role)
            node_actions = actions(node)
            keep = should_keep(
                role, name, description, node_text, node_states, parent_record
            )
            next_parent_id = parent_id
            next_parent_record = parent_record
            if keep:
                node_id = f"n{len(nodes) + len(app_nodes) + 1}"
                record = {
                    "id": node_id,
                    "parent_id": parent_id,
                    "role": role,
                    "name": name,
                    "description": description,
                    "text": node_text,
                    "bounds": bounds(node),
                    "states": node_states,
                    "actions": node_actions,
                }
                app_nodes.append(record)
                next_parent_id = node_id
                next_parent_record = record
            if depth >= MAX_DEPTH:
                truncated = True
                continue
            try:
                children = [node[index] for index in range(node.childCount)]
            except Exception:
                children = []
            next_in_document = in_document or role == "document web"
            ordered = order_children(children, next_in_document)
            pending.extend(
                (child, next_parent_id, depth + 1, next_parent_record, next_in_document)
                for child in reversed(ordered)
            )
        app_nodes = prune_empty_containers(app_nodes)
        if len(app_nodes) > 1:
            nodes.extend(app_nodes)

    renumber_nodes(nodes)
    print(json.dumps({"nodes": nodes, "truncated": truncated}, ensure_ascii=False))


if __name__ == "__main__":
    main()
