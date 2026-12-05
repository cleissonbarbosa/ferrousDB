"""The app icon in 3D, animated, for the promotional video (`docs/promo`).

It traces `gui/assets/icon/ferrousdb-1024.png` (`trace.py`), makes each part of
it a solid (an enamel badge: the cream tile on an edge of steel, the horse, its
blanket, the stripes and the dot standing on it), and renders, on a clear
background, the clip the video ends with, into `docs/promo/public/icon/<clip>/`:

- `assemble`: the tile comes forward and the parts land on it one by one; its
  last frame is also the icon of the first picture of the video.

    flatpak run org.blender.Blender -b --factory-startup -P "$PWD/docs/promo/blender/icon.py" -- assemble

With no clip named it only builds the scene, in a scene of its own.
"""

import importlib.util
import math
import os
import sys

import bpy
import numpy as np
from bpy_extras import anim_utils

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.normpath(os.path.join(HERE, "..", "..", ".."))
ICON = os.path.join(REPO, "gui", "assets", "icon", "ferrousdb-1024.png")
OUT = os.path.join(REPO, "docs", "promo", "public", "icon")
SCENE = "FerrousDB icon"
FPS = 30
SIZE = 1080


def load_trace():
    # By its path: Python has a module of its own called `trace`.
    spec = importlib.util.spec_from_file_location("icon_trace", os.path.join(HERE, "trace.py"))
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def icon_pixels():
    image = bpy.data.images.load(ICON, check_existing=True)
    w, h = image.size
    pixels = np.empty(w * h * 4, dtype=np.float32)
    image.pixels.foreach_get(pixels)
    # Blender keeps the bottom row first.
    return pixels.reshape(h, w, 4)[::-1].astype(np.float64)


def linear(srgb):
    def one(c):
        c /= 255.0
        return c / 12.92 if c <= 0.04045 else ((c + 0.055) / 1.055) ** 2.4

    return tuple(one(float(c)) for c in srgb) + (1.0,)


def material(name, srgb, roughness, metallic=0.0, coat=0.0):
    mat = bpy.data.materials.get(name) or bpy.data.materials.new(name)
    mat.use_nodes = True
    bsdf = mat.node_tree.nodes["Principled BSDF"]
    bsdf.inputs["Base Color"].default_value = linear(srgb)
    bsdf.inputs["Roughness"].default_value = roughness
    bsdf.inputs["Metallic"].default_value = metallic
    bsdf.inputs["Coat Weight"].default_value = coat
    bsdf.inputs["Coat Roughness"].default_value = 0.08
    return mat


def rounded(loop, per_corner=32):
    """The tile as a clean rounded square the size of the traced one: the traced
    line wavers by a fraction of a pixel, and the rounded edge would show it."""
    (x0, y0), (x1, y1) = loop.min(0), loop.max(0)
    x, y = loop[:, 0], loop[:, 1]
    area = abs(0.5 * float((x * np.roll(y, -1) - np.roll(x, -1) * y).sum()))
    r = math.sqrt(max((x1 - x0) * (y1 - y0) - area, 0.0) / (4 - math.pi))
    points = []
    corners = ((x1 - r, y0 + r, -90), (x1 - r, y1 - r, 0), (x0 + r, y1 - r, 90), (x0 + r, y0 + r, 180))
    for cx, cy, start in corners:
        for k in range(per_corner + 1):
            t = math.radians(start + 90 * k / per_corner)
            points.append((cx + r * math.cos(t), cy + r * math.sin(t)))
    return np.array(points)


def solid(name, loops, bottom, thickness, bevel, materials, collection):
    """The outlines, filled, raised from `bottom` by `thickness`, edges rounded."""
    data = bpy.data.curves.new(name, "CURVE")
    data.dimensions = "2D"
    data.fill_mode = "BOTH"
    data.extrude = thickness / 2 - bevel
    data.bevel_depth = bevel
    data.bevel_resolution = 4
    # The rounding goes inside the outline, not beyond it.
    data.offset = -bevel
    for loop in loops:
        spline = data.splines.new("POLY")
        spline.points.add(len(loop) - 1)
        co = np.zeros((len(loop), 4))
        co[:, 0] = (loop[:, 0] - 512.0) / 512.0
        co[:, 1] = (512.0 - loop[:, 1]) / 512.0
        co[:, 3] = 1.0
        spline.points.foreach_set("co", co.ravel())
        spline.use_cyclic_u = True
    shape = bpy.data.objects.new(name + " outline", data)
    collection.objects.link(shape)
    depsgraph = bpy.context.evaluated_depsgraph_get()
    mesh = bpy.data.meshes.new_from_object(shape.evaluated_get(depsgraph))
    mesh.name = name
    bpy.data.objects.remove(shape)
    bpy.data.curves.remove(data)
    mesh.shade_smooth()
    mesh.set_sharp_from_angle(angle=math.radians(40))
    for mat in materials:
        mesh.materials.append(mat)
    if len(materials) > 1:
        # The face, the sides and the back.
        normals = np.zeros(len(mesh.polygons) * 3)
        mesh.polygons.foreach_get("normal", normals)
        z = normals.reshape(-1, 3)[:, 2]
        index = np.where(z > 0.55, 0, np.where(z < -0.55, 2, 1)).astype(np.int32)
        mesh.polygons.foreach_set("material_index", index)
    obj = bpy.data.objects.new(name, mesh)
    obj.location.z = bottom + thickness / 2
    # Where it rests on the tile: every clip starts from there.
    obj["rest_z"] = obj.location.z
    collection.objects.link(obj)
    return obj


def build():
    """The scene: the badge, its lights and the camera. Returns its objects by name."""
    scene = bpy.data.scenes.get(SCENE)
    if scene:
        for obj in list(scene.objects):
            bpy.data.objects.remove(obj)
    else:
        scene = bpy.data.scenes.new(SCENE)
    if bpy.context.window:
        bpy.context.window.scene = scene
    collection = scene.collection

    cream = material("Cream", (240, 238, 214), 0.5, coat=0.2)
    steel = material("Steel", (176, 180, 186), 0.22, metallic=1.0)
    plum = material("Plum", (42, 4, 48), 0.4, coat=0.25)
    cyan = material("Cyan", (0, 173, 192), 0.38, coat=0.25)
    coral = material("Coral", (240, 97, 79), 0.3, coat=0.4)

    parts = load_trace().parts(icon_pixels())
    parts["tile"] = [rounded(parts["tile"][0])]
    root = bpy.data.objects.new("Icon", None)
    collection.objects.link(root)
    objects = {"Icon": root}
    layers = [
        # name, materials, bottom, thickness, bevel
        ("tile", [cream, steel, steel], -0.16, 0.16, 0.035),
        ("horse", [plum], 0.0, 0.05, 0.01),
        ("blanket", [cyan], 0.05, 0.03, 0.008),
        ("stripes", [cream], 0.08, 0.014, 0.005),
        ("dot", [coral], 0.05, 0.07, 0.03),
    ]
    for name, materials, bottom, thickness, bevel in layers:
        obj = solid(name, parts[name], bottom, thickness, bevel, materials, collection)
        obj.parent = root
        objects[name] = obj

    camera = bpy.data.objects.new("Camera", bpy.data.cameras.new("Camera"))
    camera.data.lens = 100
    camera.location = (0.0, 0.0, 7.0)
    collection.objects.link(camera)
    scene.camera = camera
    objects["Camera"] = camera

    def light(name, kind, energy, location, size=1.0, size_y=None, color=(1, 1, 1)):
        data = bpy.data.lights.new(name, kind)
        data.energy = energy
        data.color = color
        if kind == "AREA":
            data.shape = "RECTANGLE"
            data.size = size
            data.size_y = size_y or size
        obj = bpy.data.objects.new(name, data)
        obj.location = location
        aim = obj.constraints.new("TRACK_TO")
        aim.target = root
        collection.objects.link(obj)
        objects[name] = obj
        return obj

    light("Key", "AREA", 480, (-3.2, 3.0, 5.0), size=3.0)
    light("Fill", "AREA", 150, (4.0, -2.0, 3.5), size=4.0, color=(0.85, 0.92, 1.0))
    light("Rim", "AREA", 900, (0.5, 5.0, -2.5), size=2.0, color=(1.0, 0.9, 0.75))
    sweep = light("Sweep", "AREA", 0, (-6.0, 0.0, 6.5), size=0.25, size_y=8.0)
    sweep.constraints.clear()
    # Only a gleam on what is glossy: it lights nothing.
    sweep.data.diffuse_factor = 0.0

    world = bpy.data.worlds.get(SCENE) or bpy.data.worlds.new(SCENE)
    world.use_nodes = True
    world.node_tree.nodes["Background"].inputs["Color"].default_value = linear((20, 25, 29))
    world.node_tree.nodes["Background"].inputs["Strength"].default_value = 1.0
    scene.world = world

    render = scene.render
    render.engine = "BLENDER_EEVEE"
    render.resolution_x = render.resolution_y = SIZE
    render.resolution_percentage = 100
    render.fps = FPS
    render.film_transparent = True
    render.use_motion_blur = True
    render.motion_blur_shutter = 0.6
    render.image_settings.file_format = "PNG"
    render.image_settings.color_mode = "RGBA"
    render.image_settings.compression = 30
    scene.eevee.taa_render_samples = 64
    scene.eevee.use_raytracing = True
    scene.view_settings.view_transform = "Standard"
    scene.view_settings.look = "None"
    return objects


def fcurves(obj):
    data = obj.animation_data
    if not data or not data.action:
        return []
    bag = anim_utils.action_get_channelbag_for_slot(data.action, data.action_slot)
    return bag.fcurves if bag else []


def keys(obj, path, points, interpolation="EXPO", easing="EASE_OUT"):
    """Keys `path` at each (frame, value). The move from each key to the next
    eases as said, unless the point says otherwise: (frame, value, how, easing)."""
    for point in points:
        frame, value = point[0], point[1]
        setattr(obj, path, value)
        obj.keyframe_insert(path, frame=frame)
    for curve in fcurves(obj):
        if curve.data_path != path:
            continue
        for key in curve.keyframe_points:
            how, ease = interpolation, easing
            for point in points:
                if len(point) == 4 and abs(point[0] - key.co[0]) < 0.5:
                    how, ease = point[2], point[3]
            key.interpolation = how
            key.easing = ease


def shown_from(obj, frame):
    """Hidden until `frame`."""
    for value, at in ((True, 0), (False, frame)):
        obj.hide_render = obj.hide_viewport = value
        obj.keyframe_insert("hide_render", frame=at)
        obj.keyframe_insert("hide_viewport", frame=at)
    for curve in fcurves(obj):
        if curve.data_path.startswith("hide"):
            for key in curve.keyframe_points:
                key.interpolation = "CONSTANT"


def deg(x, y, z):
    return (math.radians(x), math.radians(y), math.radians(z))


def clear(objects):
    for obj in objects.values():
        obj.animation_data_clear()
        if obj.type == "LIGHT":
            obj.data.animation_data_clear()
        obj.hide_render = obj.hide_viewport = False
        if "rest_z" in obj:
            obj.location = (0, 0, obj["rest_z"])
            obj.rotation_euler = (0, 0, 0)
            obj.scale = (1, 1, 1)
    objects["Icon"].location = (0, 0, 0)
    objects["Icon"].rotation_euler = (0, 0, 0)
    objects["Icon"].scale = (1, 1, 1)


def sweep(objects, start, end):
    """A thin light passes over the face, left to right."""
    light = objects["Sweep"]
    light.data.energy = 0
    light.data.keyframe_insert("energy", frame=start - 1)
    light.data.energy = 260
    light.data.keyframe_insert("energy", frame=start)
    light.data.keyframe_insert("energy", frame=end)
    light.data.energy = 0
    light.data.keyframe_insert("energy", frame=end + 1)
    keys(light, "location", [(start, (-5.5, 1.5, 6.5)), (end, (5.5, -1.5, 6.5))], "SINE", "EASE_IN_OUT")
    light.rotation_euler = deg(0, 0, -15)


# The pose it rests in: turned a little, so that it is seen to be a solid.
REST = deg(-7, 12, 0)


def assemble(objects):
    """2 s: the tile comes forward from the dark; the horse, the blanket, the
    stripes and the dot land on it, one after the other; a light passes; it
    rests, the same from frame 53 to the last, which the video holds."""
    clear(objects)
    root, camera = objects["Icon"], objects["Camera"]
    keys(root, "location", [(1, (0.3, -0.4, -6.0)), (24, (0, 0, 0))])
    keys(root, "rotation_euler", [(1, deg(50, -30, 16)), (32, REST, "SINE", "EASE_IN_OUT")])
    # Low enough that no part comes so near the camera that it leaves the frame.
    landings = [
        # part, first frame, frames to land, from how high, turned by
        ("horse", 10, 16, 1.3, 10),
        ("blanket", 15, 14, 1.1, -8),
        ("stripes", 19, 13, 0.9, 5),
        ("dot", 23, 12, 0.8, 0),
    ]
    for name, start, length, height, turn in landings:
        part = objects[name]
        rest_z = part["rest_z"]
        shown_from(part, start)
        keys(part, "location", [(start, (0, 0, rest_z + height)), (start + length, (0, 0, rest_z))])
        keys(part, "rotation_euler", [(start, deg(0, 0, turn)), (start + length, deg(0, 0, 0))])
        if name == "dot":
            keys(part, "scale", [(start, (0.2, 0.2, 0.2)), (start + length, (1, 1, 1))])
    keys(camera, "location", [(1, (0, 0, 7.3)), (36, (0, 0, 6.9))], "SINE", "EASE_OUT")
    sweep(objects, 34, 52)
    return 1, 60


CLIPS = {"assemble": assemble}


def render(objects, clip):
    first, last = CLIPS[clip](objects)
    scene = bpy.data.scenes[SCENE]
    scene.frame_start, scene.frame_end = first, last
    scene.render.filepath = os.path.join(OUT, clip, "")
    bpy.ops.render.render(animation=True, scene=SCENE)


def main():
    args = sys.argv[sys.argv.index("--") + 1 :] if "--" in sys.argv else []
    objects = build()
    for clip in args:
        render(objects, clip)


if __name__ == "__main__":
    main()
