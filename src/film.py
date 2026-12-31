"""Runs inside Blender, on the machine that asked for the frames: puts them
together in a video. What to do comes as one line of JSON."""

import json
import os
import sys

import bpy

task = json.loads(sys.stdin.buffer.readline())
images = task["images"]
scene = bpy.context.scene
render = scene.render

first = bpy.data.images.load(images[0])
# H.264 keeps the colour of every two pixels, so it takes no odd sizes.
render.resolution_x, render.resolution_y = (side - side % 2 for side in first.size)
render.resolution_percentage = 100

editor = scene.sequence_editor_create()
# `sequences` until Blender 4.4.
strips = editor.strips if hasattr(editor, "strips") else editor.sequences
strip = strips.new_image("frames", images[0], 1, 1)
strip.directory = os.path.dirname(images[0]) + os.sep
for image in images[1:]:
    strip.elements.append(os.path.basename(image))
strip.frame_final_duration = len(images)
scene.frame_start, scene.frame_end = 1, len(images)

# The images already have the look of the scene: it is not applied twice.
scene.view_settings.view_transform = "Standard"
# Blender takes a whole number of frames, and what to divide it by.
render.fps = max(1, round(task["rate"]))
render.fps_base = render.fps / task["rate"]
if hasattr(render.image_settings, "media_type"):
    render.image_settings.media_type = "VIDEO"
render.image_settings.file_format = "FFMPEG"
render.ffmpeg.format = "MPEG4"
render.ffmpeg.codec = "H264"
render.ffmpeg.constant_rate_factor = "HIGH"
render.use_file_extension = False
render.filepath = task["video"]
bpy.ops.render.render(animation=True)
