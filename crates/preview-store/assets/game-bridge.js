/**
 * 游戏预览桥接脚本，运行在纯净游戏页面中，通过 postMessage 与 /view 父页面通信。
 * 提供：场景树获取、节点详情、属性更新、高亮、控制台助手。
 */
(function () {
  "use strict";

  // Only the debug page embeds the game. Direct entry keeps Cocos untouched.
  if (window.parent === window) return;

  var ready = false;
  var pending = [];
  var nodeCounter = 0;
  var nodesById = {};
  var componentsById = {};

  function ensureReady() {
    if (ready) return true;
    var cc = window.cc;
    if (cc && cc.director && cc.director.getScene) {
      ready = true;
      initConsoleHelpers();
      return true;
    }
    return false;
  }

  function flushPending() {
    if (!ensureReady()) return;
    while (pending.length) {
      var msg = pending.shift();
      handleMessage(msg);
    }
  }

  window.addEventListener("message", function (e) {
      if (e.origin !== location.origin || e.source !== window.parent || e.source === window) return;
    if (!e.data || !e.data.type) return;
    if (!ensureReady()) {
      pending.push(e.data);
      return;
    }
    handleMessage(e.data);
  });

  // 定时尝试 flush 未处理的消息（等待 Cocos 初始化）
  var initTimer = setInterval(function () {
    if (ensureReady()) {
      flushPending();
      clearInterval(initTimer);
    }
  }, 300);

  function handleMessage(msg) {
    var type = msg.type;
    var id = msg.id;
    try {
      switch (type) {
        case "GET_SCENE_TREE":
          reply(id, "SCENE_TREE", { tree: serializeSceneTree(msg.search) });
          break;
        case "GET_NODE_DETAILS":
          reply(id, "NODE_DETAILS", { details: serializeNodeDetails(msg.nodeId) });
          break;
        case "UPDATE_NODE_PROP":
          reply(id, "UPDATE_RESULT", { success: updateNodeProp(msg.nodeId, msg.prop, msg.value) });
          break;
        case "UPDATE_NODE_VEC":
          reply(id, "UPDATE_RESULT", { success: updateNodeVec(msg.nodeId, msg.vecName, msg.axis, msg.value) });
          break;
        case "UPDATE_COMPONENT_PROP":
          reply(id, "UPDATE_RESULT", { success: updateComponentProp(msg.componentId, msg.prop, msg.value) });
          break;
        case "UPDATE_COMPONENT_FIELD":
          reply(id, "UPDATE_RESULT", { success: updateComponentField(msg.componentId, msg.fieldKey, msg.value, msg.fieldType) });
          break;
        case "HIGHLIGHT_NODE":
          reply(id, "HIGHLIGHT_RESULT", { success: highlightNode(msg.nodeId) });
          break;
        case "LOG_NODE":
          reply(id, "LOG_RESULT", { success: logNode(msg.nodeId) });
          break;
        case "INIT_HELPERS":
          reply(id, "HELPERS_READY", { success: initConsoleHelpers() });
          break;
        default:
          reply(id, "ERROR", { message: "Unknown type: " + type });
      }
    } catch (err) {
      reply(id, "ERROR", { message: err.message || String(err) });
    }
  }

  function reply(id, type, payload) {
    if (window.parent !== window) {
      window.parent.postMessage(Object.assign({ id: id, type: type }, payload), location.origin);
    }
  }

  // ---------------------------------------------------------------------------
  // Scene Tree Serialization
  // ---------------------------------------------------------------------------

  function serializeSceneTree(search) {
    nodeCounter = 0;
    nodesById = {};
    var cc = window.cc;
    var scene = cc.director.getScene();
    if (!scene) return null;
    search = (search || "").toLowerCase();
    return serializeNode(scene, 0, search);
  }

  function serializeNode(node, depth, search) {
    var name = node.name || "Node";
    var matched = !search || name.toLowerCase().indexOf(search) >= 0;
    var children = [];
    var childMatched = false;

    Array.prototype.slice.call(node.children || []).forEach(function (child) {
      var serialized = serializeNode(child, depth + 1, search);
      if (serialized) {
        children.push(serialized);
        childMatched = true;
      }
    });

    if (!matched && !childMatched) return null;

    var id = node._id || ("game-preview-node-" + (++nodeCounter));
    nodesById[id] = node;

    return {
      id: id,
      name: name,
      active: !!node.active,
      activeInHierarchy: !!node.activeInHierarchy,
      childCount: (node.children || []).length,
      depth: depth,
      children: children.length ? children : undefined
    };
  }

  // ---------------------------------------------------------------------------
  // Node Details Serialization
  // ---------------------------------------------------------------------------

  function serializeNodeDetails(nodeId) {
    var node = nodesById[nodeId];
    if (!node) return null;

    componentsById = {};
    var components = [];
    var comps = Array.prototype.slice.call(node._components || node.components || []);

    comps.forEach(function (comp, idx) {
      var compId = "comp-" + idx;
      componentsById[compId] = comp;
      var name = componentName(comp);
      var schema = componentSchema(name, comp);
      var fields = [];

      schema.rows.forEach(function (row) {
        var key = row.rawKey || row.key;
        var value = comp[key];
        fields.push({
          key: row.key,
          name: row.name,
          type: row.type,
          value: serializeFieldValue(value, row.type),
          options: row.options
        });
      });

      components.push({
        id: compId,
        name: name,
        title: schema.title || name,
        enabled: comp.enabled !== false,
        fields: fields
      });
    });

    return {
      id: nodeId,
      name: node.name || "",
      active: !!node.active,
      activeInHierarchy: !!node.activeInHierarchy,
      position: getVec(node, "position", "getPosition"),
      scale: getVec(node, "scale", "getScale"),
      eulerAngles: getVec(node, "eulerAngles"),
      components: components
    };
  }

  function serializeFieldValue(value, type) {
    if (type === "color") return colorToHex(value);
    if (type === "bool") return !!value;
    if (type === "number") return Number(value) || 0;
    if (value == null) return "";
    return String(value);
  }

  function componentName(comp) {
    return comp && (comp.__classname__ || comp._name || comp.name || (comp.constructor && comp.constructor.name)) || "Component";
  }

  // ---------------------------------------------------------------------------
  // Property Updates
  // ---------------------------------------------------------------------------

  function updateNodeProp(nodeId, prop, value) {
    var node = nodesById[nodeId];
    if (!node) return false;
    if (prop === "active") node.active = !!value;
    else if (prop === "name") node.name = String(value);
    return true;
  }

  function updateNodeVec(nodeId, vecName, axis, rawValue) {
    var node = nodesById[nodeId];
    if (!node || !axis) return false;
    var value = getVec(node, vecName) || { x: 0, y: 0, z: 0 };
    value[axis] = Number(rawValue) || 0;
    if (vecName === "position" && typeof node.setPosition === "function") node.setPosition(value.x, value.y, value.z);
    else if (vecName === "scale" && typeof node.setScale === "function") node.setScale(value.x, value.y, value.z);
    else if (vecName === "eulerAngles" && typeof node.setRotationFromEuler === "function") node.setRotationFromEuler(value.x, value.y, value.z);
    return true;
  }

  function updateComponentProp(componentId, prop, value) {
    var component = componentsById[componentId];
    if (!component) return false;
    if (prop === "enabled") component.enabled = !!value;
    return true;
  }

  function updateComponentField(componentId, fieldKey, value, fieldType) {
    var component = componentsById[componentId];
    if (!component) return false;
    var schema = componentSchema(componentName(component), component);
    var row = schema.rows.filter(function (r) { return r.key === fieldKey; })[0];
    if (!row) return false;
    var key = row.rawKey || row.key;
    if (fieldType === "bool" || row.type === "bool") component[key] = !!value;
    else if (fieldType === "number" || row.type === "number") component[key] = Number(value) || 0;
    else if (fieldType === "color" || row.type === "color") component[key] = hexToColor(value, component[key]);
    else component[key] = value == null ? "" : String(value);
    return true;
  }

  // ---------------------------------------------------------------------------
  // Highlight
  // ---------------------------------------------------------------------------

  function highlightNode(nodeId) {
    var node = nodesById[nodeId];
    if (!node) return false;
    try {
      var cc = window.cc;
      var UITransform = cc.UITransform || cc.UITransformComponent;
      var Graphics = cc.Graphics || cc.GraphicsComponent;
      if (!UITransform || !Graphics || !cc.Node) return false;

      var transform = node.getComponent && node.getComponent(UITransform);
      var width = Number(transform && (transform.width || (transform.contentSize && transform.contentSize.width))) || 80;
      var height = Number(transform && (transform.height || (transform.contentSize && transform.contentSize.height))) || 80;
      var anchorX = Number(transform && transform.anchorX);
      var anchorY = Number(transform && transform.anchorY);
      if (!Number.isFinite(anchorX)) anchorX = 0.5;
      if (!Number.isFinite(anchorY)) anchorY = 0.5;

      var marker = new cc.Node("__GAME_PREVIEW_NODE_HIGHLIGHT__");
      node.addChild(marker);
      marker.layer = node.layer;
      var markerTransform = marker.addComponent(UITransform);
      if (markerTransform.setContentSize) markerTransform.setContentSize(width, height);
      markerTransform.width = width;
      markerTransform.height = height;
      var graphics = marker.addComponent(Graphics);
      graphics.lineWidth = 4;
      if (cc.Color) graphics.strokeColor = new cc.Color(52, 194, 227, 255);
      graphics.rect(-width * anchorX, -height * anchorY, width, height);
      graphics.stroke();
      setTimeout(function () {
        if (cc.isValid ? cc.isValid(marker) : marker.isValid !== false) marker.destroy();
      }, 2000);
      return true;
    } catch (err) {
      return false;
    }
  }

  function logNode(nodeId) {
    var node = nodesById[nodeId];
    if (!node) return false;
    window.__gamePreviewSelectedNode = node;
    console.log("__gamePreviewSelectedNode", node);
    return true;
  }

  // ---------------------------------------------------------------------------
  // Helpers
  // ---------------------------------------------------------------------------

  function getVec(node, prop, method) {
    var value = node && node[prop];
    if (!value && method && typeof node[method] === "function") {
      try { value = node[method](); } catch (_) {}
    }
    return value || { x: 0, y: 0, z: 0 };
  }

  function colorToHex(value) {
    if (!value) return "#ffffff";
    if (typeof value.toHEX === "function") {
      try {
        var hex = value.toHEX();
        if (hex && typeof hex === "string") {
          hex = hex.replace(/^#/, "");
          if (hex.length === 6 || hex.length === 8) return "#" + hex.substring(0, 6);
        }
      } catch (_) {}
    }
    var r = Math.round(Number(value.r) || 0);
    var g = Math.round(Number(value.g) || 0);
    var b = Math.round(Number(value.b) || 0);
    return "#" + [r, g, b].map(function (v) { return (v < 16 ? "0" : "") + v.toString(16); }).join("");
  }

  function hexToColor(hex, fallback) {
    if (!hex || typeof hex !== "string") return fallback;
    hex = hex.replace("#", "");
    if (hex.length === 3) hex = hex.split("").map(function (c) { return c + c; }).join("");
    if (hex.length !== 6 && hex.length !== 8) return fallback;
    var r = parseInt(hex.substring(0, 2), 16) || 0;
    var g = parseInt(hex.substring(2, 4), 16) || 0;
    var b = parseInt(hex.substring(4, 6), 16) || 0;
    var a = hex.length === 8 ? (parseInt(hex.substring(6, 8), 16) || 0) : 255;
    var cc = window.cc;
    if (cc && cc.Color) return new cc.Color(r, g, b, a);
    return fallback || { r: r, g: g, b: b, a: a };
  }

  // ---------------------------------------------------------------------------
  // Component Schema
  // ---------------------------------------------------------------------------

  var DYNAMIC_BLACKLIST = { node: 1, enabled: 1, uuid: 1, __prefab: 1, __editorExtras__: 1, _enabled: 1, _objFlags: 1, _id: 1, name: 1, _name: 1 };

  function componentSchema(name, comp) {
    var schemas = hardcodedSchemas();
    var hit = schemas[name] || schemas["cc." + name];
    if (hit) return hit;
    var dyn = buildDynamicSchema(comp);
    if (dyn && dyn.rows.length) return dyn;
    return { title: name, rows: [] };
  }

  function buildDynamicSchema(comp) {
    if (!comp || typeof comp !== "object") return null;
    var rows = [];
    var keys = Object.keys(comp);
    for (var i = 0; i < keys.length; i++) {
      var k = keys[i];
      if (k.charAt(0) === "_" || k.charAt(0) === "$" || k === "__classname__" || k === "__proto__" || k === "constructor") continue;
      if (DYNAMIC_BLACKLIST[k]) continue;
      var v = comp[k];
      var t = typeof v;
      if (t === "function") continue;
      if (t === "boolean") { rows.push({ name: k, key: k, type: "bool" }); continue; }
      if (t === "number") { rows.push({ name: k, key: k, type: "number" }); continue; }
      if (t === "string") { rows.push({ name: k, key: k, type: "string" }); continue; }
      if (v && t === "object" && typeof v.r === "number" && typeof v.g === "number" && typeof v.b === "number") {
        rows.push({ name: k, key: k, type: "color" }); continue;
      }
    }
    rows.sort(function (a, b) { return a.name.localeCompare(b.name); });
    return { title: "", rows: rows };
  }

  function hardcodedSchemas() {
    return {
      "cc.UITransform": {
        title: "cc.UITransform",
        rows: [
          { name: "width", key: "width", type: "number" },
          { name: "height", key: "height", type: "number" },
          { name: "anchorX", key: "anchorX", type: "number" },
          { name: "anchorY", key: "anchorY", type: "number" },
          { name: "priority", key: "priority", type: "number" }
        ]
      },
      "cc.Label": {
        title: "cc.Label",
        rows: [
          { name: "string", key: "string", type: "textarea" },
          { name: "fontSize", key: "fontSize", type: "number" },
          { name: "lineHeight", key: "lineHeight", type: "number" },
          { name: "color", key: "color", type: "color" },
          { name: "overflow", key: "overflow", type: "number" },
          { name: "enableBold", key: "enableBold", type: "bool" },
          { name: "enableItalic", key: "enableItalic", type: "bool" },
          { name: "enableUnderline", key: "enableUnderline", type: "bool" }
        ]
      },
      "cc.Sprite": {
        title: "cc.Sprite",
        rows: [
          { name: "color", key: "color", type: "color" },
          { name: "grayscale", key: "grayscale", type: "bool" },
          { name: "flipX", key: "flipX", type: "bool" },
          { name: "flipY", key: "flipY", type: "bool" },
          { name: "fillType", key: "fillType", type: "number" },
          { name: "fillStart", key: "fillStart", type: "number" },
          { name: "fillRange", key: "fillRange", type: "number" }
        ]
      },
      "cc.Widget": {
        title: "cc.Widget",
        rows: [
          { name: "top", key: "top", type: "number" },
          { name: "bottom", key: "bottom", type: "number" },
          { name: "left", key: "left", type: "number" },
          { name: "right", key: "right", type: "number" },
          { name: "alignMode", key: "alignMode", type: "number" },
          { name: "isAlignTop", key: "isAlignTop", type: "bool" },
          { name: "isAlignBottom", key: "isAlignBottom", type: "bool" },
          { name: "isAlignLeft", key: "isAlignLeft", type: "bool" },
          { name: "isAlignRight", key: "isAlignRight", type: "bool" },
          { name: "isAlignHorizontalCenter", key: "isAlignHorizontalCenter", type: "bool" },
          { name: "isAlignVerticalCenter", key: "isAlignVerticalCenter", type: "bool" }
        ]
      },
      "cc.Button": {
        title: "cc.Button",
        rows: [
          { name: "interactable", key: "interactable", type: "bool" },
          { name: "transition", key: "transition", type: "number" },
          { name: "zoomScale", key: "zoomScale", type: "number" },
          { name: "duration", key: "duration", type: "number" }
        ]
      },
      "cc.Layout": {
        title: "cc.Layout",
        rows: [
          { name: "type", key: "type", type: "number" },
          { name: "resizeMode", key: "resizeMode", type: "number" },
          { name: "paddingLeft", key: "paddingLeft", type: "number" },
          { name: "paddingRight", key: "paddingRight", type: "number" },
          { name: "paddingTop", key: "paddingTop", type: "number" },
          { name: "paddingBottom", key: "paddingBottom", type: "number" },
          { name: "spacingX", key: "spacingX", type: "number" },
          { name: "spacingY", key: "spacingY", type: "number" },
          { name: "cellSize.width", key: "cellSize", rawKey: "cellSize", type: "string" },
          { name: "startAxis", key: "startAxis", type: "number" }
        ]
      },
      "cc.RichText": {
        title: "cc.RichText",
        rows: [
          { name: "string", key: "string", type: "textarea" },
          { name: "fontSize", key: "fontSize", type: "number" },
          { name: "lineHeight", key: "lineHeight", type: "number" },
          { name: "maxWidth", key: "maxWidth", type: "number" }
        ]
      },
      "cc.EditBox": {
        title: "cc.EditBox",
        rows: [
          { name: "string", key: "string", type: "string" },
          { name: "fontSize", key: "fontSize", type: "number" },
          { name: "fontColor", key: "fontColor", type: "color" },
          { name: "placeholder", key: "placeholder", type: "string" },
          { name: "placeholderFontSize", key: "placeholderFontSize", type: "number" },
          { name: "placeholderFontColor", key: "placeholderFontColor", type: "color" },
          { name: "maxLength", key: "maxLength", type: "number" }
        ]
      },
      "cc.ProgressBar": {
        title: "cc.ProgressBar",
        rows: [
          { name: "progress", key: "progress", type: "number" },
          { name: "mode", key: "mode", type: "number" },
          { name: "totalLength", key: "totalLength", type: "number" },
          { name: "reverse", key: "reverse", type: "bool" }
        ]
      },
      "cc.Slider": {
        title: "cc.Slider",
        rows: [
          { name: "progress", key: "progress", type: "number" },
          { name: "slideEvents", key: "slideEvents", type: "string" }
        ]
      },
      "cc.Toggle": {
        title: "cc.Toggle",
        rows: [
          { name: "isChecked", key: "isChecked", type: "bool" },
          { name: "checkEvents", key: "checkEvents", type: "string" }
        ]
      },
      "cc.ScrollView": {
        title: "cc.ScrollView",
        rows: [
          { name: "horizontal", key: "horizontal", type: "bool" },
          { name: "vertical", key: "vertical", type: "bool" },
          { name: "inertia", key: "inertia", type: "bool" },
          { name: "brake", key: "brake", type: "number" },
          { name: "elastic", key: "elastic", type: "bool" },
          { name: "bounceDuration", key: "bounceDuration", type: "number" },
          { name: "scrollEvents", key: "scrollEvents", type: "string" }
        ]
      },
      "cc.PageView": {
        title: "cc.PageView",
        rows: [
          { name: "sizeMode", key: "sizeMode", type: "number" },
          { name: "direction", key: "direction", type: "number" },
          { name: "scrollThreshold", key: "scrollThreshold", type: "number" },
          { name: "pageTurningEventTiming", key: "pageTurningEventTiming", type: "number" },
          { name: "pageEvents", key: "pageEvents", type: "string" }
        ]
      },
      "cc.Mask": {
        title: "cc.Mask",
        rows: [
          { name: "type", key: "type", type: "number" },
          { name: "inverted", key: "inverted", type: "bool" },
          { name: "alphaThreshold", key: "alphaThreshold", type: "number" }
        ]
      },
      "cc.Animation": {
        title: "cc.Animation",
        rows: [
          { name: "defaultClip", key: "defaultClip", type: "string" },
          { name: "clips", key: "clips", type: "string" },
          { name: "playOnLoad", key: "playOnLoad", type: "bool" }
        ]
      },
      "cc.ParticleSystem": {
        title: "cc.ParticleSystem",
        rows: [
          { name: "duration", key: "duration", type: "number" },
          { name: "emissionRate", key: "emissionRate", type: "number" },
          { name: "life", key: "life", type: "number" },
          { name: "startColor", key: "startColor", type: "color" },
          { name: "endColor", key: "endColor", type: "color" },
          { name: "totalParticles", key: "totalParticles", type: "number" },
          { name: "autoRemoveOnFinish", key: "autoRemoveOnFinish", type: "bool" }
        ]
      },
      "cc.AudioSource": {
        title: "cc.AudioSource",
        rows: [
          { name: "clip", key: "clip", type: "string" },
          { name: "volume", key: "volume", type: "number" },
          { name: "loop", key: "loop", type: "bool" },
          { name: "playOnAwake", key: "playOnAwake", type: "bool" },
          { name: "mute", key: "mute", type: "bool" }
        ]
      },
      "cc.Camera": {
        title: "cc.Camera",
        rows: [
          { name: "projection", key: "projection", type: "number" },
          { name: "fov", key: "fov", type: "number" },
          { name: "near", key: "near", type: "number" },
          { name: "far", key: "far", type: "number" },
          { name: "orthoHeight", key: "orthoHeight", type: "number" },
          { name: "clearFlags", key: "clearFlags", type: "number" },
          { name: "clearColor", key: "clearColor", type: "color" }
        ]
      },
      "cc.VideoPlayer": {
        title: "cc.VideoPlayer",
        rows: [
          { name: "resourceType", key: "resourceType", type: "number" },
          { name: "remoteURL", key: "remoteURL", type: "string" },
          { name: "clip", key: "clip", type: "string" },
          { name: "volume", key: "volume", type: "number" },
          { name: "mute", key: "mute", type: "bool" },
          { name: "loop", key: "loop", type: "bool" },
          { name: "keepAspectRatio", key: "keepAspectRatio", type: "bool" },
          { name: "fullscreenOnClicked", key: "fullscreenOnClicked", type: "bool" },
          { name: "playOnAwake", key: "playOnAwake", type: "bool" }
        ]
      },
      "cc.WebView": {
        title: "cc.WebView",
        rows: [
          { name: "url", key: "url", type: "string" }
        ]
      },
      "cc.BlockInputEvents": {
        title: "cc.BlockInputEvents",
        rows: []
      },
      "cc.MissingScript": {
        title: "cc.MissingScript",
        rows: [
          { name: "_scriptUuid", key: "_scriptUuid", type: "string" }
        ]
      }
    };
  }

  // ---------------------------------------------------------------------------
  // Console Helpers
  // ---------------------------------------------------------------------------

  function initConsoleHelpers() {
    var cc = window.cc;
    if (!cc || cc.__gamePreviewConsoleHelpersReady) return false;
    cc.__gamePreviewConsoleHelpersReady = true;

    function walk(visitor) {
      var root = cc.director.getScene();
      if (!root) return;
      var idx = 0;
      function step(node) {
        node.__gamePreviewTreeIndex = idx++;
        visitor(node);
        Array.prototype.slice.call(node.children || []).forEach(step);
      }
      step(root);
    }

    function getByKey(key) {
      var target = null;
      var num = Number(key);
      var useIdx = Number.isFinite(num) && String(key).trim() !== "";
      walk(function (node) {
        if (target) return;
        if (useIdx && node.__gamePreviewTreeIndex === num) target = node;
        if (!useIdx && String(node.name || "").toLowerCase() === String(key || "").toLowerCase()) target = node;
      });
      return target;
    }

    function printTree(node, depth) {
      var children = Array.prototype.slice.call(node.children || []);
      var prefix = new Array(depth + 1).join("  ");
      var label = prefix + "[" + (node.__gamePreviewTreeIndex || 0) + "] " + (node.name || "Node");
      if (children.length) {
        console.groupCollapsed(label);
        children.forEach(function (child) { printTree(child, depth + 1); });
        console.groupEnd();
      } else {
        console.log(label, node);
      }
    }

    cc.tree = function (key) {
      walk(function () {});
      var root = key == null ? cc.director.getScene() : getByKey(key);
      if (!root) return "未找到节点";
      printTree(root, 0);
      return "使用 cc.cat(id/name) 查看节点，cc.list(name) 搜索节点，cc.where(id/name/node) 高亮节点。";
    };

    cc.cat = getByKey;

    cc.list = function (keyword) {
      var result = [];
      walk(function (node) {
        if (!keyword || String(node.name || "").toLowerCase().indexOf(String(keyword).toLowerCase()) >= 0) {
          result.push(node);
        }
      });
      return result.length === 1 ? result[0] : result;
    };

    cc.where = function (target) {
      var node = target && target.name ? target : getByKey(target);
      if (!node) return null;
      highlightNode(node._id || node.name);
      return node;
    };

    return true;
  }
})();
