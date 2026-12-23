#let plain = 1
#let partial = text.with(fill: red)
#let alias = text
#let closure = (x) => x
#plain #partial #alias #closure
#{ let f = partial; f }
