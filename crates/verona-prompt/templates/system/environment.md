# Environment

- Working directory: {{ working_directory }}
- Platform: {{ platform }}
- Date: {{ date }}
{% if git %}
- Git branch: {{ git.branch if git.branch else "none (detached HEAD)" }}
{% if git.commit %}
- Git commit: {{ git.commit }}
{% endif %}
- Uncommitted changes: {{ "yes" if git.uncommitted_changes else "no" }}
{% if git.diff_summary %}
- Git changes: {{ git.diff_summary }}
{% endif %}
{% elif git_unavailable %}
- Git: the git state of the working directory could not be read
{% else %}
- Git: the working directory is not in a git repository
{% endif %}
