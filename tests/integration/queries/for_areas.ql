[out:csv(level,n,names;false)];
area[admin_level~"^[2-8]$"];
for->.g(t["admin_level"])
{
  make group level=g.val,n=g.count(deriveds),names=g.set(t["name"]);
  out;
}
