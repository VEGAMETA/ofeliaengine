# Tracing one convex collider from sprite alpha

Checked 2026-12-13 for [E13-5](../adr/0125-2d-scenes-and-tools.md). The
[editor scenarios](ux/2d.md#2d-physics-shapes) compare Godot, Unity, Paper2D and Tiled.
The command makes one editable polygon, so the preview must show what survives the
physics backend. No implementation code was copied.

- [Godot 4.5, BitMap](https://raw.githubusercontent.com/godotengine/godot/4.5/scene/resources/bit_map.cpp)
  (MIT) traces boundaries with marching squares and simplifies the resulting contours.
  This preserves separate pieces and recesses for workflows that can use them. We take
  the adjustable threshold and preview. Tracing every contour would add work that a
  single convex shape discards.
- [OpenCV 4.12.0, approxPolyN](https://raw.githubusercontent.com/opencv/opencv/4.12.0/modules/imgproc/src/approx.cpp)
  (Apache-2.0) greedily contracts a convex polygon using edge intersections and added
  area. A vertex budget fits Box2D well. Intersections can enlarge a shape beyond the
  drawing, so we pick vertices from the original hull instead.
- [Box2D 3.2.0, hull.c](../../third_party/box2d/src/hull.c) (MIT, vendored)
  welds points, orders the boundary and removes near-collinear vertices. Running it
  in body space for the preview gives the same answer when parents scale a shape.
  It accepts at most eight input points, so reduction happens first.

Each row of visible pixel cells contributes just the endpoints of its top and bottom
edges. Everything between the two extremes is already in their convex hull. Matching
consecutive spans combine into one rectangle. The existing collision fitter uses
[A. M. Andrew's monotone chain (1979)](https://doi.org/10.1016/0020-0190(79)90072-3)
to form the outer hull of all those corners. On a repeating sprite, every interior
copy lies between translated copies at the extremes. Keep the two outer full copies
and the last clipped copy on each axis.

When the budget is smaller than the hull, split the chord with the greatest distance
to an omitted vertex until the budget is met. This takes at most eight passes, has
deterministic ties and can cut corners. A transparent gap between islands is spanned.
The artist can inspect both effects before committing one undo step.
