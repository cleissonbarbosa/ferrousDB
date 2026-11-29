#!/usr/bin/env python3
"""Makes tabular digits the default in Atkinson Hyperlegible Next.

egui does not apply OpenType features, so `tnum` cannot be switched on at run
time, and the default digits have different widths, which misaligns numbers in
columns. This writes a copy of the font whose digits are the tabular ones the
font already ships. Needs fontTools; run it from the `gui` directory.
"""
from fontTools.ttLib import TTFont

SOURCE = "assets/fonts/AtkinsonHyperlegibleNext.ttf"
TARGET = "assets/fonts/AtkinsonHyperlegibleNext-Tabular.ttf"

font = TTFont(SOURCE)
gsub = font["GSUB"].table
lookups = {
    index
    for record in gsub.FeatureList.FeatureRecord
    if record.FeatureTag == "tnum"
    for index in record.Feature.LookupListIndex
}
tabular = {}
for index in lookups:
    for subtable in gsub.LookupList.Lookup[index].SubTable:
        tabular.update(getattr(subtable, "ExtSubTable", subtable).mapping)

for table in font["cmap"].tables:
    for code, glyph in table.cmap.items():
        table.cmap[code] = tabular.get(glyph, glyph)

font.save(TARGET)
