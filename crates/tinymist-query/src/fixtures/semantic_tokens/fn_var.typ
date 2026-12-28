#let plain = 1
#let partial = text.with(fill: red)
#let alias = text
#let closure = (x) => x
#plain #partial #alias #closure
#{ let f = partial; f }
#let f = text.with(fill: red)
#type(f) #repr(f) #f
#{ let f = 1; f; f = text; f; f = 2; f }
#let (g, h) = (text, 1)
#g #h
