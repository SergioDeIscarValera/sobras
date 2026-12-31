"""Runs inside Blender, on each machine: opens a scene once and renders the
frames it is told. After `--` come the version that Blender must be and
whether to `look` at the scene or to `work`."""

import json
import os
import sys
import traceback

import bpy

version, mode = sys.argv[sys.argv.index("--") + 1 :][:2]
scene = bpy.context.scene
render = scene.render


def say(text):
    sys.stdout.write(f"\n@sobras {text}\n")
    sys.stdout.flush()


def missing():
    def matters(path):
        # Scenes point at the brushes that come with Blender, wherever it was.
        own = "/datafiles/assets/" in path.replace("\\", "/")
        # Blender names the folder of a simulation even if it was saved in the
        # scene: `unbaked` knows if it matters.
        own = own or "/blendcache_" in path.replace("\\", "/")
        # A name with a part to fill in stands for several files.
        return path and not own and "<" not in path and path not in texts

    # Notes and scripts: none of them runs, nor shows in the image.
    texts = {bpy.path.abspath(text.filepath, library=text.library) for text in bpy.data.texts}

    paths = filter(matters, bpy.utils.blend_paths(absolute=True, packed=False))
    return sorted({path for path in paths if not os.path.exists(path)})


def unbaked():
    """Simulations need the frame before, and here each frame may go to
    another machine: they only come out right from what Blender has saved."""

    def saved(thing, modifier, bake):
        # Blender does not say if it is baked, but it only packs what is there.
        # Nothing changes: this scene is never written.
        try:
            done = bpy.ops.object.geometry_node_bake_pack_single(
                session_uid=thing.session_uid, modifier_name=modifier.name, bake_id=bake.bake_id
            )
        except RuntimeError:
            return False
        return "FINISHED" in done

    def kept(cache):
        if not cache.is_baked or not (cache.use_disk_cache or cache.use_external):
            return cache.is_baked
        name = os.path.splitext(os.path.basename(bpy.data.filepath))[0]
        folder = cache.filepath if cache.use_external else f"//blendcache_{name}"
        return os.path.isdir(bpy.path.abspath(folder))

    def simulations(thing):
        for modifier in thing.modifiers:
            if not modifier.show_render:
                continue
            if modifier.type == "NODES":
                for bake in modifier.bakes:
                    if bake.node and bake.node.bl_idname == "GeometryNodeSimulationOutput":
                        yield modifier.name, saved(thing, modifier, bake)
            elif modifier.type in ("CLOTH", "SOFT_BODY"):
                yield modifier.name, kept(modifier.point_cache)
            elif modifier.type == "PARTICLE_SYSTEM":
                system = modifier.particle_system
                if system.settings.type != "HAIR" or system.use_hair_dynamics:
                    yield modifier.name, kept(system.point_cache)
            elif modifier.type == "DYNAMIC_PAINT" and modifier.canvas_settings:
                for surface in modifier.canvas_settings.canvas_surfaces:
                    yield modifier.name, kept(surface.point_cache)
            elif modifier.type == "FLUID" and modifier.fluid_type == "DOMAIN":
                domain = modifier.domain_settings
                folder = bpy.path.abspath(domain.cache_directory)
                yield modifier.name, domain.has_cache_baked_data and os.path.isdir(folder)

    found = {
        f"{thing.name}: {name}"
        for thing in scene.objects
        for name, done in simulations(thing)
        if not done
    }
    world = scene.rigidbody_world
    if world and world.enabled and world.collection and world.collection.objects:
        if not kept(world.point_cache):
            found.add("Rigid Body World")
    return sorted(found)


def look():
    make_images()
    say(
        json.dumps(
            {
                "frames": [scene.frame_start, scene.frame_end, scene.frame_step],
                "engine": render.engine,
                "rate": render.fps / render.fps_base,
                "extension": render.file_extension,
                "missing": missing(),
                "unbaked": unbaked(),
            }
        )
    )


def use_graphics_card():
    """Cycles stays in the processor unless it is told of a card."""
    choices = bpy.context.preferences.addons["cycles"].preferences
    for kind in ("OPTIX", "CUDA", "HIP", "ONEAPI", "METAL"):
        try:
            choices.compute_device_type = kind
        except TypeError:
            # This Blender was built without it.
            continue
        choices.refresh_devices()
        cards = [device for device in choices.devices if device.type == kind]
        if cards:
            for device in choices.devices:
                device.use = device in cards
            scene.cycles.device = "GPU"
            return
    scene.cycles.device = "CPU"


def make_images():
    """Each frame is one file, even in a scene that is set to make a video."""
    render.use_file_extension = True
    settings = render.image_settings
    # Until Blender 5.0 only the format says that it is a video.
    if getattr(settings, "media_type", None) == "VIDEO":
        settings.media_type = "IMAGE"
        settings.file_format = "PNG"
    elif settings.file_format in ("FFMPEG", "AVI_JPEG", "AVI_RAW"):
        settings.file_format = "PNG"


def prepare():
    make_images()
    if render.engine == "CYCLES":
        use_graphics_card()
    # What does not change from one frame to the next stays in memory.
    render.use_persistent_data = True
    threads = int(os.environ["SOBRAS_THREADS"])
    if threads < os.cpu_count():
        render.threads_mode, render.threads = "FIXED", threads


def work():
    prepare()
    say("ready")
    for line in sys.stdin.buffer:
        task = json.loads(line)
        try:
            frame = int(task["item"])
            render.filepath = os.path.join(task["folder"], f"{frame:04d}")
            scene.frame_set(frame)
            bpy.ops.render.render(write_still=True)
            say(0 if os.listdir(task["folder"]) else 1)
        except Exception:
            traceback.print_exc()
            say(1)


if bpy.app.version_string.split()[0] != version:
    sys.exit(f"this is Blender {bpy.app.version_string}, and not {version}: join the pool again")
{"look": look, "work": work}[mode]()
