# Image requests from another program

Another program on this computer, such as Chat Sage, can ask Image Sage for
images. Image Sage makes them with the local engine and the settings from
Settings → Local, saves them as PNG files, and exits. No window opens. The
images use the LoRAs that are selected for the model in the prompt bar of the
Image Sage window, at the strengths set there; the settings file holds that
selection (`chosenLoras`).

```
imagesage.exe --generate <request file>
```

The code is in `src-tauri/src/local.rs` (`run_file_request`). It runs before
the Tauri app is built, so the single-instance plugin does not send the
request to an open Image Sage.

## The request file

A JSON file. Only `prompt` and `outputFolder` are necessary.

| Field | Meaning | Default |
| --- | --- | --- |
| `prompt` | What the image shows. Image Sage adds the model's prompt start and negative prompt from the settings. | |
| `outputFolder` | Full path of the folder for the PNG files. Image Sage creates it. | |
| `count` | How many images, 1 to 50. | 1 |
| `size` | Width and height, each a multiple of 16 from 256 to 4096. | `1024x1024` |
| `quality` | `low`, `medium`, or `high`. It sets the sampling steps. | `medium` |
| `model` | `chroma1-hd`, `qwen-image-2.1`, or `z-image-turbo`. An Image Sage version that does not know a model refuses the request. | `chroma1-hd` |
| `seed` | The seed of image 1, from 0 to 2147483647. Image 2 uses the next seed, and so on. The same seed, prompt, size, quality, and model make the same image again. Image Sage 0.19.0 and later; an older version ignores it. | A new random seed for each image |

## The answer

Image Sage writes one JSON object on each line of standard output. The
program that starts Image Sage must give it a pipe for standard output.

```
{"event":"loading"}
{"event":"engine","line":"[INFO ] loading the diffusion model"}
{"event":"ready"}
{"event":"progress","image":1,"count":2,"step":5,"steps":30}
{"event":"image","image":1,"count":2,"path":"D:\\Out\\imagesage-1794330000-1.png","seed":1234567}
{"event":"done","paths":["D:\\Out\\imagesage-1794330000-1.png","D:\\Out\\imagesage-1794330000-2.png"]}
```

While the model loads, each line that the engine writes comes as an `engine`
line, and `ready` comes when the model is loaded (both after 0.19.0). The
engine lines stop before the engine gets the prompt, so they never hold it.
A caller that stops a silent Image Sage must not count an `engine` line as
progress. Each `image` line has the seed of that image (0.19.0 and later). A failure
ends with `{"event":"error","message":"..."}`. The exit code is 0
when every image was made, and 1 after an error.

## Rules for the caller

- Free the GPU memory first. The local model needs most of a 32 GB card, so
  the caller must unload its own model before the request.
- To cancel, end the Image Sage process. The engine stops with it.
- If an engine already runs (for example the Image Sage window has a model
  loaded), the request fails with an error, because two models do not fit in
  the GPU memory together.
