[out:csv(name,n;false)];area[boundary=administrative][admin_level=8];foreach->.a{way[building](area.a);make s name=a.u(t["name"]),n=count(ways);out;}
