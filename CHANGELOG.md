# Changelog

## Harness additions

- `file action=diff` no longer calls a scene unchanged after a material colour, a light or a lens was edited. It now compares materials with their nodes, links and nested node groups, lights, cameras, worlds, images, actions, armatures and other object data (each in a list of its own, once, with the `objects` that use it and old and new values), the active camera, render, colour-management, compositor and view layer settings (`scene_settings`), and per object the modifier settings with Geometry Nodes inputs, constraints, pose, physics, animation, custom properties, material per face, UVs, vertex group weights, shape keys, colour and other attributes and smooth faces. Datablocks the scene does not use but a save keeps are compared too (`unused`), with their geometry; meshes among them are listed under `meshes`. One that was renamed or replaced by a copy is compared with the one whose material slot, node or socket it took (`replaces`); when slots shifted and that is not certain, the candidates are in `may_replace`. What could not be read, such as an add-on's nodes, edits still open in Edit Mode or painted pixels not saved yet, is listed under `incomplete`; `identical` is true only when nothing differs and nothing is incomplete. Every reply also says what is never compared (`not_compared`), and cut lists carry their full count. Existing fields are unchanged, except that keys and drivers moving an object no longer count as `transform`; the channels they leave alone, or that muted animation leaves alone, still do.
- A failed call or atomic batch says "rolled back" only when that is proven. One that ends in another mode, such as Edit Mode, is now undone in full; before, vertex positions and weights could stay changed. A call that starts in Edit, Sculpt, Texture Paint or Particle Edit mode is not rolled back, and the error says so. With undo switched off, a failed call no longer changes the mode or adds an undo step.
- `assets action=search` for Poly Haven textures gives each one's real width and height in metres (or `size unknown`), filters on the width with `min_width` and `max_width` before `limit`, and with `sheet=true` adds one picture of the first 16 thumbnails, numbered like the lines. The import reply for a texture gives its real size too.
- `mesh_edit op=boolean` reports what it did to each target, applied or with `keep_modifier`: volume before and after in world space, solid pieces, sealed cavities and through-holes, or why they were not checked (an open mesh, or pieces that face inward beside others). Overlapping parts of one target are counted separately. It warns when the geometry did not change, when a union leaves more pieces than before, when faces of a consistent target point inward afterwards and when the volume goes the wrong way or changes too little to judge, and then keeps the cutter and names the targets (`failed_targets`). The cutter also stays when the result could not be checked at all. With `keep_modifier`, objects that share a mesh each get their own modifier. The facts are in each object's `boolean`.
- `mesh_edit op=boolean solver=MANIFOLD` uses EXACT, and says so, for a target when only one of target and cutter is mirrored: Blender 5.3 adds there instead of removing, and the reverse.
- `file action=export verify_reimport=true` on FBX and glTF fails (MISMATCH, `parity` false, `verify.lost_modifiers`) when an object the view layer does not evaluate (in an excluded collection, or disabled in viewports) is written without its modifiers, and names it. It used to pass, expecting the same unevaluated data. The other formats evaluate such objects or leave them out.
- On FBX, `verify_reimport` expects the objects the exporter chooses, so `collection`, `use_active_collection`, `use_visible`, `object_types`, excluded collections, instances and curves, texts, surfaces and metaballs no longer give a false mismatch.
- The object count of an FBX or glTF export, and what glTF `verify_reimport` expects, follow the same choice: the exporter's collection, visibility and object type filters, cameras and lights included, and `use_selection` in `options` over `selected` and `objects`.
- A glTF export counts the objects inside collection instances, and `verify_reimport` expects them (repeated and nested instances, modifiers, the exporter's filters and same-named materials included) instead of failing every such file. That holds when each object is linked first to the collection it is instanced through, together with its parent and children. For anything else (also `export_hierarchy_full_collections` with an instance, an instance that is switched off, objects in one that make instances of their own, an offset collection that is instanced with `export_hierarchy_flatten_objs` or by an animated object, and instances in another scene with `use_active_scene=false`) `parity` is false with status `not_verified`, `verify.instances` names the object and the reason, and where the content itself is uncertain the reply counts the scene's objects only and says so (`not_counted`). `left_out` names what `collection` leaves out of an instance. Positions are not compared, with or without instances.
- glTF `verify_reimport` no longer counts the icosphere Blender's importer adds to draw bones, which failed every rigged export.
- `file action=export verify_reimport=true` on FBX also compares shape key names (all but the reference key) and bone names with their parents against the records of the written file, so a key the exporter drops (a modifier before the Armature, for example) is named and `parity` is false instead of passing on geometry alone. What cannot be told apart is "not verified". Animation clips are not checked.
- `material action=texture_set` works on texture files in the server, without Blender: `pack` channels of several images into one (ORM and any other mapping, with constants, per-channel inversion and a common `size`), `invert` (gloss to roughness, or one channel such as the green of a DirectX normal map), `height_to_normal` (Sobel, `strength`, OpenGL or DirectX green), `resize` (nearest powers of two by default, `filter`), `seamless` (offset and edge blend, with the seam error before and after) and `to_8bit` / `to_16bit`. It writes a PNG, reports its size and SHA-256, and `assign` wires it into a material with the right colour space. `material set` textures take `{"image", "channel"}` to feed one channel of a packed image.
- `assets` drives Blender's asset library: `mark` and `unmark` objects, collections, materials and node groups (catalog path, tags, description, author, previews), `catalogs` lists or creates catalogs in the library's `blender_assets.cats.txt`, `inspect_file` lists the assets of another .blend without opening it, and `import_asset` appends or links one of them (a collection optionally as an instance). User preferences are only read.
- `object action=swap_prototype` changes what collection-instance empties and Geometry Nodes Object/Collection inputs instance (`prototype`, `from_prototype`, `socket`), with `dry_run` and counts before and after.
- `object action=cloth`: Cloth with Blender's presets or explicit settings, `pin` by vertex group, height or selection, colliders, `frames`, a bounded `bake` (at most 1000 frames) and `apply_at_frame`, reporting the simulation time.
- `render action=buffer` lists the layers and passes of the last foreground render with their size and min/max/mean, and writes them (or `passes`) as EXR or PNG files, depth normalised for PNG.
- `file action=merge` assembles the open scene from collections of several .blend files (append or link) into a target collection, resolving name clashes with `on_conflict` (rename, replace, skip), then optionally saves atomically (`save_as`) and cold-reopens the result. Replacing a collection preserves child collections and objects still used elsewhere.

## 0.8.0

### New

- The add-on panel has a History section with the latest calls, and its status now redraws when a client connects (#93). Thanks to TZFC.
- `mesh_edit op=decimate` measures how far the surface moved and warns when shape was lost (#92).
- `render` warns when keyed animation replaces an unkeyed pose (#91).
- `session action=list` tells live Blender instances from stale and unreadable records (#90).

### Changed

- Guarded exec refuses the `bpy.ops.wm` operators that reset, open, revert, recover or save the file or the preferences (#100, #101). Thanks to shiwng.

### Faster

- On large meshes the mesh analysis takes about half the time and the UV overlap check about a third less, on several cores. Results are unchanged.
- The PNG CRC-32 takes about a fifth less time.

### Fixed

- A cancel no longer loses the undo step of an edit (#96), and stops `textures` and relinking loops (#99).
- `save_as` and `save_copy` with `atomic=true` keep the replaced file as a backup (#97).
- A cancel during `render action=start` is no longer swallowed.

Thanks to rmfraess for #90 to #92, #96, #97 and #99.

## 0.7.0

### New

- `uv method=audit` finds real UV overlaps, between islands and inside one, with the islands and areas involved. Stacked copies count as findings too, so a layout that used to pass may now be reported (#87).
- `file action=new` takes `empty` to start without the startup cube, camera and light (#85).
- `look` with `isolate` works in the camera and pose views, and `shading=material` says which image it shows when that is not the one linked to Base Color (#86).
- `measure action=check` accepts globs in `objects`, like the other measure actions (#84).

### Changed

- `file action=import` of anything but a `.blend` puts the objects into the requested `collection`, which used to be ignored. `link`, `objects` and `collections` only work for `.blend` files and are now refused for the others (#88).

### Faster

- The UV audit and UV islands take about a fifth of the time on a mesh of 2.25 million faces. Results are unchanged.

### Fixed

- `file action=export` counts only the objects the format writes and names the ones left out, with the reason (#80, #82).
- `verify_reimport` no longer reports a mismatch for text, curves, surfaces and metaballs (#79, #81).
- `mesh_edit op=set_geometry` keeps the UVs when invalid faces are removed, gives the new faces the requested `material` when the mesh already had another one, and refuses a mesh with shape keys, which kept showing the old shape.

Thanks to rmfraess for #84 to #88 and to CamranShahvali for #79 to #82.

## 0.6.0

### Faster

- UV islands, the UV audit, duplicate detection and the CRC-32 of PNG files do the same work in less time on large meshes. Results are unchanged. `cargo run --release -p bmcp-geom --example bench` measures them.

### Fixed

- `render` with several cameras keeps the root folder of the output path instead of dropping it (#59).
- `animate` reports the frame range and duration of the scene (#61), an indexed key edit leaves the interpolation of other keyframes alone (#60), and objects that share an action are edited one at a time with the keyframes actually stored reported back.
- `mesh` refuses an empty index filter, counts the edits it really made, and honours UV units and layer names.
- UDIM textures are recognised by the `<UVTILE>` placeholder and by expanded tile numbers.
- Normal maps named with an OpenGL or DirectX suffix are recognised (#56).
- UV alignment skips islands that are not rotated or whose index is out of range.
- A data path with backslash-escaped quotes is split correctly.
- An exposure label never reads `-0.0`.

## 0.5.7

### New

- The MCP panel in Blender has a Model Libraries section to add, change or remove the Sketchfab and Poly Pizza keys. They are saved in a file only your user can read, not in Blender preferences or `.blend` files, and work at once. Environment variables and options still take priority.

### Changed

- A simpler panel: a plain connection status, with the process ID, version and setup guide under Details.

### Fixed

- An argument a tool does not have is an error that lists the ones it takes, instead of being ignored (so `undo {"action":"redo"}` no longer undoes). The same goes for batch steps, and a value that should be a list says so.
- An atomic batch refuses `file save` anywhere but last: a rollback cannot undo a file on disk.
- `object action=collection` reads the top-level `mode`.
- `animate action=camera_path` follows a curve that already existed, and refuses a parented camera instead of misplacing it.
- Saved viewpoints render as saved even when the camera is animated.
- `material` textures `replace` and `unpack` no longer throw away painted or packed pixels without `discard_changes`.
- `animate action=clear` keeps drivers and clears shape key animation.
- Blender 4.5: `animate action=clear` with a `path` no longer deletes the keys of another object that shares the action.
- Blender 4.2 and 4.5: `render` accepts EEVEE under any of its names.
- Blender 4.2: the temporary light groups of a render are removed afterwards.
- `file relink` and `purge` mark the file as changed and can be undone.
- `stage` switches the transparent background off with the shadow catcher, and `lighting=sun` keeps a sky or HDRI world.
- Clearer errors for a missing export path, a bare object name in `inspect` or `set`, and an unknown object type; `doctor` notices a disabled extension.
- A call that names an `instance` no longer waits behind a Blender being launched or calls for other instances.
- `render action=start` renders with the Blender that is editing the scene, not whichever install is found first. `--blender` and `BLENDER_PATH` still win.

## 0.5.6

### New

- `assets` takes a `source`: `polyhaven` (the default, as before), `sketchfab` or `polypizza`. Sketchfab search lists downloadable models with author, licence, face count, download size and animation; import downloads the .glb (or the glTF archive, unpacked safely) and needs a Sketchfab API token (`--sketchfab-token` or `BMCP_SKETCHFAB_TOKEN`). Poly Pizza search and import need an API key (`--polypizza-key` or `BMCP_POLYPIZZA_KEY`). Downloads are cached per model, and the import reply gives the credit line when the licence asks for one. Keys are redacted from debug output, sent only to their own service over HTTPS with redirects refused, and removed from the environment of the Blenders the server starts. Downloaded models are imported only when every file they refer to is embedded or inside their own folder.

### Security

- A server without the bridge next to it (`cargo install`) loads a downloaded bridge only if its SHA-256 matches the one pinned in the crate, and checks the cached copy every time. Releases now carry a `SHA256SUMS` file. A source build without pinned checksums asks you to build the bridge instead of downloading it (#46).

### Changed

- When the active Blender dies, calls fail until you choose another with `session action=use` or `launch`, instead of silently moving to whichever is left (possibly your own open window). A window you close and reopen is picked up as before.
- `render action=run` and `start` refuse `percentage`, `adaptive_threshold`, `max_bounces`, `film_transparent`, `view_transform`, `exposure` and `settings`, which they used to ignore.
- A `bake` that would replace an image in use by anything but an earlier bake of the same object is refused. Images baked by older versions count as in use.

### Fixed

- `measure action=islands` counts connected faces as one island, not one each (#45).
- A headless `look` no longer leaves a `Render Result` behind for the next `undo` to spend itself on (#33).
- `look` restores the output colour mode and depth and the view's colour look.
- `file action=export verify_reimport=true` works with a single object in the scene and no longer changes the frame range, current frame or frame rate.
- `object action=drop` moves a parent with its children and drops the lowest object first, so stacks rest on each other.
- Moving an object to a collection keeps it in the rigid body world and constraint collections.
- `object action=collection` with `unlink` or `exclude` and a mistyped name is an error, not a new collection.
- `object action=duplicate` copies the changes made in edit mode.
- `measure action=distance` also compares edge against edge, so crossing shapes report their real gap.
- `measure action=camera_pick` looks through objects hidden from render.
- `mesh_edit op=fill_holes` leaves the other normals alone; `op=delete_loose` works with a box `select`.
- `uv method=audit` measures texel density by the area of Blender's triangles, so concave and warped faces read right.
- `render action=start` can no longer pick up a change sent after it.
- A render job's checkpoint is removed when the server stops during the job.
- Two servers starting at once no longer collide while copying the bridge.
- `BMCP_READ_ONLY=1`, `BMCP_FACTORY_STARTUP=1` and empty `BMCP_EXEC` or `BLENDER_PATH` no longer stop the server from starting.
- A Poly Haven `resolution` such as `4K` is read as 4k; an unreadable one is an error instead of another size.

## 0.5.5

### New

- Every tool takes an optional `instance` (a Blender pid): the call goes to that instance without changing the active one, so several agents can share one server, each on its own Blender. `render` status, image and cancel with `instance` see only the jobs started from it. On a `batch` it goes on the call, not on a step.
- `render action=post` (Blender 5.0 or newer) post-processes saved images without touching the scene, in a background Blender (`--factory-startup`) that needs no session: OIDN denoise through the compositor's Denoise node with albedo and normal guides (passes of a multilayer EXR, found automatically, or separate files with a `{name}` placeholder) and `prefilter`; `effects` (glare with type, threshold and strength, lens dispersion for chromatic aberration, sharpening, a vignette with amount and roundness); `view_transform`, `look`, `exposure`, `gamma`; `exposures` (the field `run` uses for exposure copies) for several EV variants of one image; and a `.cube` LUT (3D or 1D, with its domain) applied by the server to the display images. `files` takes paths and globs; results go next to the inputs with a `suffix` or into `output_dir`, as EXR (scene-linear), 16-bit PNG or JPEG (`file_format`), written through a temporary name. Each output comes back with its size, SHA-256, mean luminance and a noise figure; a glob does not pick up the results of an earlier run. `sheet=true` adds a before/after contact sheet. Post-only fields given with another render action are refused instead of ignored.

### Changed

- The server keeps a connection to every instance it launched or addressed. A headless instance used to exit 2 s after another one became active; it now runs until `session action=close` or until the server stops.

### Fixed

- `look` with `shading=material` or `solid` shows an unlinked Principled Base Color instead of the default grey (Workbench reads the viewport colour); materials whose colour comes from other nodes are named in the reply.
- `mesh_edit op=decimate` with `preserve_normals=true` carries custom split normals over (Data Transfer from an unmodified copy); without it the reply says they were not kept.
- `measure action=check profile=game` reports collapsed UVs as info, not a warning, when no material on the object samples an image texture.
- `measure action=section` pairs the crossings of a concave face along the cut line instead of around the face, so it no longer returns segments through empty space.
- `measure action=bounds` with an `offset` past the last object is an error, and `scene` leaves `next_offset` out at the end of a listing.

### Performance

- Heavy-scene collection lookups build one object-to-collections map per call, including scene master collections, instead of scanning all collections for every object.
- `scene` listings and `measure action=bounds` stop near a 100 KB row budget and report the next offset. Bounds accepts `limit` and `offset`; oversized scene rows become short omission records so pagination advances.
- File dependencies and scene audits deduplicate filesystem checks, check them up to eight at a time with the Python GIL released, and report the elapsed time when a check is slow or large.
- Datablock inspection iterates only the displayed RNA collection items. Read-write `exec` calls with no detected change explain that the file is still marked changed and recommend `read_only=true` for scripts that only read.

## 0.5.0

### Breaking

- 27 tools became 21. `docs` and `mesh_get` are `inspect` actions (`action=docs`, `action=mesh`); `check` is a `measure` action (`action=check`); `export` and `import` are `file` actions; `mesh_set` is `mesh_edit` with `op=set_geometry` (the object is `objects[0]`). Batch steps that still name the old tools keep working. Clients, prompts and allowlists that name the old tools must be updated.
- `exec` counts as a changing call whatever its `read_only` flag says: a `--read-only` server refuses it. The flag only skips the undo step and the diff; it never limited what a script could do.
- `object action=parent` without `parent` is an error; give `""` or `"none"` to clear a parent.
- `render action=image` only serves a job that succeeded, and `render start` and `assets import` refuse to run over `--connect`, where the server and Blender do not share a disk.

### New

- `material` lists materials paged and filtered (`objects`, `name` glob, `emissive`; `detail=true` adds every input with its node and image) and has `repair` and `manifest`. `repair` fixes what FBX and OBJ imports from other DCC applications leave: data maps Non-Color, colour maps sRGB, Normal Map and Bump nodes (strength kept), gloss inverted into Roughness, unconnected opacity into Alpha. Roles come from file-name suffixes ("Brick_normal_4K.png"; "Metal_Plate_01.png" is not a metal map) and the sockets fed. A map behind a mix, ramp or group is never switched to Non-Color, nor is an image that something else, in or out of scope, uses as colour; both are reported. `dry_run=true` only reports, and no image is decoded. `manifest` returns, or writes to `path`, JSON of materials with values, maps (path, colour space, UDIM tiles, nodes between) and mapping; the inline reply is capped at 100 KB.
- `material action=textures`: `mode=replace` repoints an image to a new file (refused when the file does not load), `mode=reload` skips images with unsaved edits unless `discard_changes=true`, and the list checks UDIM sets tile by tile. Sizes are shown for loaded and generated images; `detail=true` decodes the rest.
- `temperature` in kelvin on `material` set (black-body emission at luminance 1) and on `object action=create` for lights (Blender 4.5 or newer; the reply gives the light's power).
- `uv method=align` rotates UV islands so a world `direction` or an `edge` runs along +U and reports the residual angle. `uv method=audit` reports texel density (in metres per UV unit, by the scene's unit scale) and, with `direction`, how far each island is off +U.
- `batch`: up to 200 calls of the scene tools in one round trip. Every step is parsed and checked (read-only mode, exec policy, script syntax) before any runs. Atomic by default: one undo step, rolled back as a whole if a step fails, with `dry_run` and `expected_revision` (a scene revision counter that `scene` and `file` report).
- `look`: diagnostic shadings (`clay`, `face_orientation`, `material_id`, `uv_checker`), `labels`, `crop`, `clip`, and `view=compare` for the difference between two images.
- `look` review views: `view=viewpoints` and `view=cameras` put one labelled tile per saved viewpoint or camera on a sheet (nothing moves); `pose={eye, target, lens}` is a free perspective view and `section={point, normal}` an orthographic cut, for plans and sections. Camera views return the camera's `matrix_world`, lens, shift, sensor and clipping.
- `look overlay=<photo>` lays the camera or pose view over a photo (`overlay_mode=blend|edges`) and warns on an aspect mismatch; photos over 256 MiB or 100 megapixels are refused. `look view=image stats=true` gives, over the opaque pixels, mean luminance, % clipped, % near black, a 16-bin histogram and a verdict (a subject on black is not called dark).
- `animate action=camera_path` keys an orbit (a turntable; whole turns of a linear orbit loop, other sweeps end on the requested angle), a fly-through of saved viewpoints or a ride along a curve, and sets the frame range. Frames are checked against Blender's 0..1048574 before anything changes. It works on `PathCamera` unless `camera` names another and replaces that camera's earlier path.
- `object create kind=curve` takes `options.splines` (several POLY, BEZIER or NURBS splines with handles, radius, tilt), `options.profile` and `options.replace`; values beyond 1e6 m are refused. The reply lists each spline's length.
- `file action=diff path=<checkpoint>` reports the objects added, removed and modified since a checkpoint, read in a separate background Blender. It writes nothing, and objects in edit mode are compared as last stored.
- `render action=start|status|cancel|image`: background renders from a checkpoint, with a cropped preview of the result.
- `render action=settings` reads what a render would use (engine and every engine installed, device, frame range, resolution, region, output, sampling, denoising, light paths, colour management, passes) and warns about conflicts such as GPU without a compute device. `action=configure` sets typed fields (engine, device, resolution, percentage, camera, samples, denoise, adaptive_threshold, time_limit, max_bounces, film_transparent, region, view_transform, exposure, frames, output) and any scene path in `settings`, validated with the valid choices on error, as one undo step. It returns each property with its old and new value, what the engine cannot take, warnings (a Cycles option while EEVEE is active, a value Blender clamped) and the effective result. Both can be steps of a `batch`.
- `measure`: batched ray casts with hit material, `islands`, `nearest`, `camera_pick`, `surface_sample`, `section` and a `placement` audit. `measure action=check` has a `scene` profile: missing assets and libraries, colour spaces, visibility mismatches, orphans.
- `object`: `scatter` (seeded, reproducible copies over surfaces, avoiding exclusion footprints), `drape`, custom properties, `shared_policy` for shared mesh data, `yaw_only`, curves from points, granular visibility and collections. `modifier list` shows Geometry Nodes inputs by name.
- `material` patches safely, maps textures, replaces and lists textures; `uv` adds planar, transform, transfer and audit. `mesh_edit` works on parts of a mesh (extrude, inset, bevel, sharp, material by face), keeps custom normals and separates meshes.
- `stage`: local HDRI, two-point perspective, depth of field, clip, shift and colour management; named viewpoints saved in the .blend.
- `scene` manages view layers. `file`: `deps`, `relink`, `purge`, `validate` (header, size, SHA-256 and an optional cold reopen in a fresh Blender), atomic saves and verified checkpoints. `file action=export` can read the written file back (`verify_reimport`) and returns a receipt with size and SHA-256; `action=import` appends or links chosen objects and collections from a .blend.
- Remote bridge: start Blender with `BMCP_TCP_LISTEN` and connect with `--connect host:port --token ...` (or `BMCP_CONNECT`, `BMCP_TOKEN`). `--tcp-listen` makes the Blenders the server launches listen too.
- `session launch` takes `factory_startup`; `session list` shows the bridge version, mode, capabilities and exec policy. Tool replies carry structured content.
- `scene` inventory columns `matrix`, `props`, `light`, `cam`, `tris` and `inst`, also as structured data; `instances=true` lists the evaluated instances (collection, Geometry Nodes, vertex/face, particle) with instancer, prototype and world matrix, paged with `limit` (at most 1000) and `offset`.
- `measure action=check profile=heavy`: top objects by evaluated triangles including instances, texture memory per image, identical meshes, images and materials that are not shared (and the memory dedupe recovers), coincident objects, render subdivision above `max_subdiv`, heavy objects hidden in the viewport that still render, render-only modifiers, estimated render memory. Objects under a viewport proxy count unproxied.
- `file action=dedupe` merges datablocks proven identical: meshes equal in every element, in order, attribute, UV map and setting, checked byte for byte; images of the same file or equal packed data; numbered material copies (`Wood.001`) with the same whole node tree, color ramp stops and curve points included. It skips and reports what it cannot prove safe (shape keys, sculpt data, animation, vertex groups, vertex parents, Hook/Build/Explode/particle users, library links, unsaved images, animated materials). `dry_run=true` only plans; `kinds` limits it. One undo step.
- `object action=delete`: `dry_run` lists what would go and every reference to it, `include_children`, and `mode=unlink` (leaves children where they are) keeps objects and their data so references stay valid. A real delete reports the references it cleared.
- `object action=proxy`: `options.display` (bounds or wire) or `options.decimate` (viewport-only Decimate, which also shows in export, measure and triangle counts); `options.clear=true` restores.
- `object action=collection` modes `create` (under `parent`), `rename`, `reparent` and `flags`.
- `render passes`: z, mist, normal, position, vector, ao, diffuse_color, glossy_color, emission, shadow, object_index, material_index, cryptomatte_object/material/asset, denoising_albedo/normal, uv and light_groups, enabled on every rendered view layer for that render only. `pass_format=exr_multilayer` (default) writes one multilayer EXR, or `<stem>_passes.exr` next to an output in another format; `pass_format=png` writes one viewable `<stem>_<pass>.png` per pass (depth and mist normalized to 16 bit with near/far reported, normals remapped to 0..1, ids as flat colours with a legend). Passes are found in the render result under their Blender 5 or 4.x names (`Object Index` or `IndexOB`, `Diffuse Color` or `DiffCol`, ...); one the result lacks is reported in `warnings`, never skipped silently.
- `render index_passes=auto` numbers rendered objects and materials for the index passes and returns the legend; `light_groups=per_light|per_collection` makes one Cycles light group per light or collection plus the world (names that sanitize alike get a `_2` suffix). Both are undone after the render.
- `render cameras` (globs) and `viewpoints` (saved with `stage`) render several cells into one directory as `<camera>.<ext>`, each with size and SHA-256; a failed cell does not stop the others and a cancelled run reports the cells it did not reach as `cancelled`. Cell names never collide with the files another cell writes (`<camera>_z.png`, `_passes.exr`, `_ev+1`) or with Windows device names (`CON`, `NUL`, `COM1`).
- `render skip_existing` keeps outputs that pass a size, header, end-marker and pixel-size check. Every output is written under a `.bmcp_part` name and renamed when complete, so a truncated EXR, TIFF or MP4 never passes for finished, and the leftovers of a killed or cancelled render are removed.
- `render` takes `file_format` (png, jpeg, exr, exr_multilayer, tiff, mp4 for animations), `color_depth`, `crop_to_region` and `exposures` (extra tonemapped files, rounded to 0.001 stops). `device`, `denoise`, `time_limit` and `region` also apply to `run` and `start`, for that render only; GPU needs a compute device enabled and preferences are never changed.
- Background render jobs run the same render code as `run` in a background Blender that loads this server's own bridge by path. `status` reports every cell (state, output, bytes, SHA-256, time, frames done) and `progress`, which counts the frames of an animation. `image` picks a cell with `camera` and a pass PNG with `pass`, shows an animation's first frame, and reports `full_resolution`, `crop_rect` and `sha256`. `start` writes exactly the file asked for (`shot.jpg.png`, `.PNG`), never a neighbour such as `shot.png`; refuses a frame range that ends before it starts before any worker exists; names default animation outputs `<prefix>_####`; and refuses to run when the output's file system (relative outputs resolved the same way for the plan and the worker) has less free space than `BMCP_MIN_FREE_GB` (default 2) plus the checkpoint, with a warning when the space cannot be measured or the variable is not a number.

### Faster

- Mutating calls in large scenes: the scene snapshot tracks full detail up to 2000 objects and names, types, transforms and visibility up to 20000 (18 ms instead of 37 ms at 5000 objects).
- Tool schemas are 17% smaller (variant docs folded into one enum, no `default: null`, numeric formats or nullable types) and the server speaks for 21 tools instead of 27.

### Fixed

- TCP bridge: a peer that has not sent the token can send at most 64 KiB, must finish the handshake in 10 s, takes one of 32 handshake slots, and learns nothing about the Blender on a wrong token. Replies to a peer that stops reading time out after 30 s instead of freezing Blender. A reply over the size limit comes back as an error instead of dropping the connection.
- Guarded exec refuses `operator.attrgetter`, numpy file readers, `ctypeslib`, class-pattern attribute reads and `bpy.ops` file saves, and `os.path` offers only string functions. It limits what a script can be talked into; it is not a sandbox.
- A panic inside a change now rolls it back like any other failure. The instance file that holds the token is private to the user on Unix. The bridge only runs blocking renders; `nodes get` no longer turns node use on.
- Background renders: a checkpoint is deleted when the worker cannot start, output is always PNG, an animation reports its first frame, and a failed job no longer shows an older image. `preview_size=0` returns text only.
- A material slot index out of range, a remesh on a scaled object, a bevel with absurd segments and an unusable bake output are refused or corrected before they hang Blender. Linked duplicates are edited once, `animate clear` removes data animation, and a fake user no longer makes data look shared.
- Calls a client sends without waiting for the answers now reach Blender in the order they were sent, so a pipelined `create` then `transform` cannot swap.
- macOS: the Blender version is read from each app bundle, so a numbered bundle no longer beats a newer `Blender.app`. Fixes #21.
- `look` diagnostic shadings (`face_orientation`, `uv_checker`) render in colour on Blender 4.2 and 4.5 (Cycles instead of the EEVEE override that only exists from 5.0). Fixes #22.
- `render start` writes exactly the file it was given instead of the neighbouring `shot.png`, and a frame range that ends before it starts is refused before any job exists. Fixes #25 and #26.
- `export` and `mesh_edit` descriptions match what they do.

## 0.2.3

- Render previews work with output formats such as BMP and OpenEXR. Preview encoding restores the scene's output settings.
- Render replies include structured canvas, crop, preview dimensions and frame metadata. Still renders report the resolved file path and size when the bridge observes a new or updated output.
- Render calls restore the original frame and subframe. An animation that stops early reports how many frames finished.

## 0.2.2

- The MCP sidebar in Blender shows the bridge status, client count, version and process ID. Copy the PID or open the setup guide from the panel.
- The extension ZIP passes Blender's manifest validator, which rejected the previous tagline.
- Baked textures return preview images on Blender 4.2.
- Object-name globs work in exports. A failed export restores the active object and selection.
- Preview sheets decode one tile at a time and compose at preview scale. Animation renders stream frame ranges and restore the output path once. Wildcard matching avoids recursive backtracking.
- Cancelling a request keeps the connection usable and targets the correct Blender job. Closing a session waits for the owned headless process to exit, and `--pid` keeps the server on the selected instance.
- Invalid script timeouts return an argument error. A successful rollback in headless mode preserves the previous unsaved-changes state.
- File commands report Blender operator failures and the CLI returns a failing exit status when a raw call fails.

## 0.2.1

Faster, measured with `docs/bench.mjs`.

- A call no longer waits for Blender's event loop between requests: reading the scene went from 5.7 ms to 0.3 ms, a line of Python from 6.7 ms to 2.6 ms.
- The bridge stays responsive for ten minutes after the last call instead of slowing down after two seconds.
- `look` draws its solid, wireframe and x-ray views offscreen when Blender has a window: four views of a 250-object scene went from 2.0 s to 0.18 s. These views now follow viewport visibility.
- Images leave Blender as JPEG and are passed through without re-encoding.
- `look` targets accept globs.
- `install` no longer refuses to run after a Blender that was killed; `launch` connects when the extension is already installed.
- `BMCP_PROFILE=1` in Blender's environment adds a timing line to every reply.

## 0.2.0

First public release.

- 26 tools: scene, inspect, set, docs, look, measure, check, object, modifier, material, nodes, mesh_get, mesh_set, mesh_edit, uv, bake, animate, stage, render, assets, export, import, file, undo, exec, session.
- Prompts (`game_asset`, `product_render`, `print_ready`, `review_scene`) and resources (`blender://scene`, `blender://file`, `blender://instances`).
- Windows, Linux and macOS.
- Install with npm or cargo; the server fetches the Blender bridge of its version when it is not shipped next to it.
