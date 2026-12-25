[out:json];
make lists
  in_empty=lrs_in("a",""),
  isect_empty=lrs_isect("a;b",""),
  union_empty=lrs_union("","b"),
  union_both=lrs_union("",""),
  min_empty=lrs_min(""),
  max_empty=lrs_max("");
out;
