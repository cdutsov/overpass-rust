[out:csv(::type,::id,name)];
area[name~"^(Vaduz|Schaan)$"][admin_level=8]->.a;
node(pivot.a);
out;
way(id:83758674);
map_to_area->.a;
node(pivot.a);
out;
