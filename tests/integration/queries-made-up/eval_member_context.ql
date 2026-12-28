[out:json];
way(2);
convert sample
  ::id=id(),
  distances=per_vertex(abs(pos()-3)),
  refs=per_member(number(ref())),
  first=per_member(lrs_in(pos(),"1;2")),
  last=per_member(lrs_max("3;" + pos()));
out;
