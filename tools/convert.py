#!/usr/bin/env python3
"""Convert a segmentation or matting ONNX into an OpenVINO IR the NPU accepts.

Handles all three models this project can use:

  selfie_segmentation.onnx       one image in, one mask out (256x256, FP16)
  rvm_mobilenetv3.onnx           RobustVideoMatting: an image plus four
                                 recurrent state tensors in, an alpha matte and
                                 four new states out (640x352, FP16)
  ppmattingv2-stdc1-human_512.onnx
                                 PP-MattingV2: one image in, one alpha matte
                                 out (512x512, FP32 -- FP16 weight compression
                                 overflows to NaN on Intel NPU)

The NPU plugin compiles only static shapes, so the dynamic batch the ONNX
exports carry is pinned here rather than at load time -- a model that reshapes
on the fly would recompile, and an NPU compile costs seconds.

RVM needs two extra things for the same reason. Its `downsample_ratio` is a
runtime input, so the sizes inside its encoder depend on a value the compiler
cannot see; left alone the NPU refuses the model outright, complaining about a
dimension of -9223372036854775808, which is OpenVINO's marker for "dynamic".
Freezing it to a constant resolves every shape. And the recurrent states have
no declared size at all, so they are discovered by running the model once on
the CPU and then pinned too.
"""
import sys
from pathlib import Path

import numpy as np
import openvino as ov
from openvino import opset13 as ops
from openvino.utils import replace_node

# Segmentation's square input, which is what MediaPipe was trained at.
SIDE = 256

# PP-MattingV2's native trained square input. On this NPU (Core Ultra X7 358H):
# 14.2 ms median at 512x512 (FP32 IR; FP16 weight compression overflows to NaN).
PP_W, PP_H = 512, 512

# RVM's input, the frame's own 16:9, and how much it downsamples before its
# recurrent encoder. At 256x256 and 0.5 the encoder saw 128x128 of a squashed
# frame and a waving hand's fingers merged into a blob; at 512x288 (encoder
# 256x144) they came out one by one; at 640x352 (encoder 320x176, 56% more
# encoder pixels) collars and heads are crisper still. Measured on this NPU
# (Core Ultra X7 358H, 30 fps cadence): 16.0 ms at 512x288, 18.7 ms at 640x352
# (p95 20.1 ms), which leaves ~13 ms for the ~4.5 ms blur/blend inside 33.3 ms.
RVM_W, RVM_H = 640, 352
RVM_RATIO = 0.5


def is_recurrent(model) -> bool:
    return any(p.get_friendly_name() == "downsample_ratio" for p in model.get_parameters())


def is_ppmatting(model, src: Path) -> bool:
    return "ppmatting" in src.name.lower() or (
        len(model.inputs) == 1
        and model.input(0).get_any_name() == "img"
        and len(model.outputs) == 1
        and model.output(0).get_any_name() == "fetch_name_0"
    )


def state_shapes(core, src: Path) -> dict:
    """Run once on the CPU to find out how big the recurrent states are."""
    request = core.compile_model(core.read_model(src), "CPU").create_infer_request()
    feed = {
        "src": np.zeros((1, 3, RVM_H, RVM_W), dtype=np.float32),
        "downsample_ratio": np.array([RVM_RATIO], dtype=np.float32),
    }
    for i in range(1, 5):
        feed[f"r{i}i"] = np.zeros((1, 1, 1, 1), dtype=np.float32)
    request.infer(feed)
    return {f"r{i}i": list(request.get_tensor(f"r{i}o").shape) for i in range(1, 5)}


def main() -> None:
    src = Path(sys.argv[1] if len(sys.argv) > 1 else "models/selfie_segmentation.onnx")
    # Named for what it is rather than for its paper, which is what the daemon,
    # the package and the panel all call it. The .onnx keeps its upstream name
    # because that is what it was downloaded as.
    dst = Path(sys.argv[2] if len(sys.argv) > 2 else "models/segmentation.xml")

    core = ov.Core()
    model = core.read_model(src)
    compress_fp16 = True

    if is_recurrent(model):
        shapes = state_shapes(core, src)
        for parameter in model.get_parameters():
            if parameter.get_friendly_name() == "downsample_ratio":
                replace_node(parameter, ops.constant(np.array([RVM_RATIO], dtype=np.float32)))
                model.remove_parameter(parameter)
                break
        shapes["src"] = [1, 3, RVM_H, RVM_W]
        model.reshape({k: ov.PartialShape(v) for k, v in shapes.items()})
        # The foreground colour estimate is never read: the daemon composites
        # the camera's own pixels. Dropped, so the NPU neither computes nor
        # copies out 1.8 MB of it every frame.
        for result in model.get_results():
            if "fgr" in result.output(0).get_names() or "fgr" in result.input_value(0).get_names():
                model.remove_result(result)
        model.validate_nodes_and_infer_types()
    elif is_ppmatting(model, src):
        model.reshape({model.input(0): ov.PartialShape([1, 3, PP_H, PP_W])})
        model.validate_nodes_and_infer_types()
        # Compressing PP-MattingV2 weights to FP16 overflows inside its decoder
        # and returns NaN on Intel NPU; keeping FP32 IR runs cleanly in ~14 ms.
        compress_fp16 = False
    else:
        model.reshape({model.input(0): ov.PartialShape([1, 3, SIDE, SIDE])})

    ov.save_model(model, dst, compress_to_fp16=compress_fp16)

    print(f"{src.name} -> {dst.name}")
    for port in (*model.inputs, *model.outputs):
        print(f"  {port.any_name:18} {port.element_type} {port.partial_shape}")


if __name__ == "__main__":
    main()
