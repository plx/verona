<environment>
<working_directory>{{ working_directory }}</working_directory>
<platform>{{ platform }}</platform>
<date>{{ date }}</date>
{% if git %}
<git>
<branch>{{ git.branch if git.branch else "none (detached HEAD)" }}</branch>
{% if git.commit %}
<commit>{{ git.commit }}</commit>
{% endif %}
<uncommitted_changes>{{ "yes" if git.uncommitted_changes else "no" }}</uncommitted_changes>
{% if git.diff_summary %}
<diff_summary>{{ git.diff_summary }}</diff_summary>
{% endif %}
</git>
{% elif git_unavailable %}
<git>git state could not be read</git>
{% else %}
<git>not a git repository</git>
{% endif %}
</environment>
