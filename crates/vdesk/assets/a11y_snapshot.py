#!/usr/bin/python3
"""Emit a bounded, pruned AT-SPI snapshot for vdesk's native service."""

import json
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


def is_active_app(app):
    try:
        for index in range(app.childCount):
            child = app[index]
            child_states = states(child)
            if "active" not in child_states:
                continue
            role = clean(child.getRoleName(), 128)
            if role != "window" or bool(clean(child.name)):
                return True
    except Exception:
        return False
    return False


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
    return own_label in (parent["name"], parent["text"])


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


def select_apps(desktop, scope):
    apps = []
    for index in range(desktop.childCount):
        try:
            app = desktop[index]
        except Exception:
            continue
        apps.append((is_active_app(app), app))
    active = [app for is_active, app in apps if is_active]
    inactive = [app for is_active, app in apps if not is_active]
    if scope == "active" and active:
        return active
    return active + inactive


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


def main():
    signal.alarm(5)
    scope = sys.argv[1] if len(sys.argv) > 1 else "all"
    desktop = pyatspi.Registry.getDesktop(0)
    nodes = []
    truncated = False
    visited = 0

    for app in select_apps(desktop, scope):
        if len(nodes) >= MAX_NODES or visited >= MAX_VISITED:
            truncated = True
            break
        app_nodes = []
        pending = [(app, None, 0, None)]
        while pending:
            node, parent_id, depth, parent_record = pending.pop()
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
            if role != "application" and "showing" not in node_states:
                continue
            node_text = text(node)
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
                children = [node[index] for index in range(node.childCount - 1, -1, -1)]
            except Exception:
                children = []
            pending.extend(
                (child, next_parent_id, depth + 1, next_parent_record) for child in children
            )
        app_nodes = prune_empty_containers(app_nodes)
        if len(app_nodes) > 1:
            nodes.extend(app_nodes)

    renumber_nodes(nodes)
    print(json.dumps({"nodes": nodes, "truncated": truncated}, ensure_ascii=False))


if __name__ == "__main__":
    main()
