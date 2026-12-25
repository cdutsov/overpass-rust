[out:json];
make numbers
  hex=number("0x1F"),
  hex_fraction=number("0x1.8p1"),
  hex_negative_exponent=number("-0X.4P-1"),
  hex_positive_exponent=number("0x1p+4"),
  hex_without_digits=number("0x"),
  hex_suffix=suffix("0x10 km"),
  exponent=number("1e3"),
  exponent_without_digits=suffix("1e km"),
  nan=number("nan(1)"),
  infinity=number("-Infinity");
out;
