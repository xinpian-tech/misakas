#set document(title: "Measuring a tree with a shadow")
#set page(paper: "a5", margin: 17mm)
#set text(size: 11pt)
#let accent = rgb("256657")
#text(fill: accent, weight: "bold", size: 9pt)[FIELD GEOMETRY / NOTE 01]
= Measuring a tree with a shadow
On level ground, a tree and a vertical stick cast shadows at the same angle to the sun. Their heights and shadow lengths form two similar triangles.

== Example measurements
#table(columns: (1fr, 1fr, 1fr), align: (left, right, right), stroke: none, inset: 6pt,
  fill: (x, y) => if y == 0 { rgb("e3f0eb") },
  table.header([*Object*], [*Height*], [*Shadow*]),
  [Stick], [1.2 m], [0.8 m],
  [Tree], [unknown], [6.0 m],
)

== Scale up
The tree’s shadow is $6.0 / 0.8 = 7.5$ times as long as the stick’s. Multiply the stick’s height by the same factor:
$ h = 1.2 "m" times 7.5 = 9.0 "m" $

#block(fill: rgb("e3f0eb"), inset: 10pt, width: 100%)[*Field tip:* Measure both shadows within a few minutes of each other, before the sun’s angle changes.]
