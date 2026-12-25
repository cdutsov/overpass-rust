[out:json];
way(id:1,2);
convert way
  ::id=id(),
  roles=per_member(role()),
  types=per_member(mtype()),
  members=per_member(pos()),
  vertices=per_vertex(pos()),
  angles=per_vertex(angle()),
  all_angles=per_member(angle()),
  members_with_a_role=count_by_role("outer");
out;
